//! Decides which build results of the main checkout are right for a branch.
//!
//! Nobody checks a directory such as `dist` before it is used: the tests of one package run against whatever
//! another package was compiled to at some time. With the main checkout's results, tests of a branch can
//! succeed although its code is broken. So results are only taken over if they were made from exactly the
//! files that the branch has. Without them the first use fails loudly, as it does in a new clone.
//!
//! What the files were when something was built is written down nowhere. But if one of them is newer than the result, it
//! may have been another one then.
//!
//! In a repository with several packages, only the files of a package and of those that it depends on count.
//!
//! It is different for native modules and generated code. Somebody may have installed them, or no build may write them again.
//! They are only left out if they were surely made from other files. If that is merely possible, a note says so.

use super::Model;
use crate::config;
use crate::deps;
use crate::dotenv;
use crate::fsx::{self, Kind};
use crate::git::{Repo, to_git};
use crate::index::{self, Entry, Index};
use crate::par;
use crate::path::{file_name, from_git, normalize};
use crate::policy::{self, Class, class_of};
use crate::python;
use serde_json::Value;
use std::cell::LazyCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

/// Sources of programs that are loaded into others.
const NATIVE: [&str; 27] = [
    "asm", "c", "cc", "cpp", "cu", "cxx", "def", "f", "f90", "go", "h", "hh", "hpp", "hxx", "inc", "inl", "ipp", "m",
    "mm", "pxd", "pxi", "pyx", "rs", "s", "swift", "tpp", "zig",
];
/// Files that say how something is compiled.
const BUILDS: [&str; 9] = [
    "CMakeLists.txt",
    "Cargo.lock",
    "Cargo.toml",
    "Makefile",
    "binding.gyp",
    "build.py",
    "build.sh",
    "meson.build",
    "setup.py",
];
/// Files from which code is generated. Those in SQL are missing, because most of them are migrations of a database.
const SCHEMAS: [&str; 10] = ["avsc", "fbs", "g4", "gql", "graphql", "graphqls", "prisma", "proto", "thrift", "tsp"];
/// Documents, pictures and styles. What compiles sources or generates code seldom reads them, but they are changed all the
/// time.
const OTHERS: [&str; 13] =
    ["adoc", "css", "gif", "ico", "jpeg", "jpg", "less", "md", "png", "rst", "scss", "svg", "webp"];

/// Stands for the time of a file that is not the same in the branch. No result is newer.
const OTHER: i128 = i128::MAX;
/// The number of what stands for everything outside of packages.
const TOP: usize = 0;

/// What native modules and generated code are made from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// Sources in a compiled language, but not the scripts that load the result.
    Native,
    /// Scripts in Python, some of which are compiled as well.
    Python,
    /// Descriptions of data and interfaces.
    Schemas,
}

impl Origin {
    const ALL: [Self; 3] = [Self::Native, Self::Python, Self::Schemas];

    /// Whether a file surely has a part in such results.
    fn needs(self, path: &Path) -> bool {
        let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
        match self {
            Self::Native => NATIVE.contains(&extension),
            Self::Python => extension == "py",
            Self::Schemas => {
                let name = file_name(path);
                let is_named = |word: &&str| name.trim_start_matches('.').starts_with(word);
                SCHEMAS.contains(&extension) || ["codegen", "graphql", "openapi", "swagger"].iter().any(is_named)
            }
        }
    }

    /// Whether a file can have a part in them although it is no source. Generators read all kinds of data and settings.
    fn may_need(self, path: &Path) -> bool {
        let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
        let controls_build =
            BUILDS.contains(&file_name(path).as_str()) || extension == "cmake" || path.starts_with(".cargo");
        let is_hidden = || path.iter().any(|name| name.to_string_lossy().starts_with('.'));
        let is_other = NATIVE.contains(&extension) || OTHERS.contains(&extension) || policy::is_source(path);
        controls_build || (self == Self::Schemas && !is_other && !is_hidden())
    }
}

/// The files of the main checkout, compared with those of a branch.
pub(super) struct Comparison {
    /// Directories with a `package.json`, and the top. Each has a number.
    packages: HashMap<PathBuf, usize>,
    /// For each package, the time of the newest file in it, or [`OTHER`].
    own: Vec<i128>,
    /// For each package, those that use it. `None` if this is not written down anywhere.
    users: Option<Vec<Vec<usize>>>,
    /// Files that are not the same in both, or were not for some time, and when each was changed.
    differing: Vec<(PathBuf, i128)>,
}

/// What the files of a branch mean for things that were built in the main checkout. Paths are relative to the top.
#[derive(Default)]
pub(super) struct Judgement {
    /// Build results that do not fit the branch.
    pub unfit: Vec<PathBuf>,
    /// Those that may not fit it.
    pub doubtful: Vec<PathBuf>,
    /// Files that are not the same in both, or were not for some time. Empty if nobody needs to know.
    pub differing: Vec<PathBuf>,
}

/// Decides about build results.
pub(super) struct Judge<'a> {
    pub repo: &'a Repo,
    pub model: &'a Model,
    /// The checkout of the branch, and what git tracks there.
    pub top: &'a Path,
    pub index: &'a Index,
    /// A time before anything was copied.
    pub since: i128,
    /// If somebody has made the checkout for himself, his files that git does not know. He may have changed others as well.
    pub own: Option<&'a [PathBuf]>,
    /// Whether build directories of Cargo are copied, or may be. They are repaired by the files that differ.
    pub has_cargo: bool,
}

impl Judge<'_> {
    pub fn decide(&self) -> Judgement {
        let main = &self.repo.main;
        let (records, results): (Vec<_>, Vec<_>) =
            among(main, &self.model.ignored).into_iter().partition(|path| policy::is_build_record(path));
        let others = self.results_among_settings();
        if results.is_empty() && records.is_empty() && others.is_empty() && !self.has_cargo {
            return Judgement::default();
        }
        let Some(comparison) = Comparison::new(self) else {
            let index = self.index;
            return Judgement {
                unfit: [results, records].concat(),
                doubtful: others.into_iter().map(|(path, _)| path).collect(),
                differing: index.entries().iter().map(|entry| from_git(index.path(entry))).collect(),
            };
        };

        let inputs = comparison.newest_inputs();
        let (mut unfit, doubtful) = self.judge_others(others, &comparison.differing);
        // What belongs to no package may be about any of them.
        let packages = |path: &PathBuf| [TOP, comparison.package_of(path)];
        let mut failing: HashSet<usize> = unfit.iter().flat_map(packages).collect();
        let mut fitting: HashSet<usize> = HashSet::new();
        let checks: LazyCell<Vec<_>, _> =
            LazyCell::new(|| records.iter().filter_map(|record| last_check(&main.join(record))).collect());
        for path in results {
            let place = main.join(&path);
            // Behind a link, all checkouts would build into the same directory.
            let is_link = fsx::meta(&place).is_ok_and(|meta| meta.kind == Kind::Link);
            let newest = if is_link { OTHER } else { inputs[comparison.package_of(&path)] };
            let (mut made, inside) = newest_file(&place);
            if made < newest && newest != OTHER {
                let inside = inside.iter().filter_map(|record| last_check(record));
                let about = checks.iter().cloned().chain(inside).filter(|(dir, _)| dir.starts_with(&place));
                made = about.map(|(_, time)| time).fold(made, i128::max);
            }
            let is_right = (newest..self.since).contains(&made);
            if !policy::is_report(&path) {
                if is_right { &mut fitting } else { &mut failing }.extend(packages(&path));
            }
            if !is_right {
                unfit.push(path);
            }
        }
        unfit.extend(records.into_iter().filter(|record| {
            let package = comparison.package_of(record);
            failing.contains(&package) || !fitting.contains(&package)
        }));
        let differing = comparison.differing.into_iter().map(|(path, _)| path).collect();
        Judgement { unfit, doubtful, differing }
    }

    /// Results in places that do not tell what they are: generated code, and native modules. All in a directory that git
    /// ignores as a whole counts as installed, but what was compiled from the project counts even there.
    fn results_among_settings(&self) -> Vec<(PathBuf, Origin)> {
        let result = |path: &PathBuf| {
            let place = self.repo.main.join(path);
            let is_file = || fsx::meta(&place).is_ok_and(|meta| meta.kind == Kind::File);
            let origin = if policy::is_generated(&place) {
                Origin::Schemas
            } else if policy::is_module(&place) && is_file() {
                Origin::Native
            } else {
                return None;
            };
            (class_of(&place) == Class::Settings).then(|| (path.clone(), origin))
        };
        let main = &self.repo.main;
        let environments = self.model.ignored.iter().filter(|path| policy::is_venv(&main.join(path)));
        let modules = environments.flat_map(|path| {
            // Of a mere copy, a package manager makes another one if a lockfile names it.
            let is_locked = !deps::projects(self.index, main, std::slice::from_ref(path)).is_empty();
            relative(main, &python::modules_from(main, &main.join(path), !is_locked))
        });
        let modules = modules.map(|path| (path, Origin::Native));
        self.model.ignored.iter().filter_map(result).chain(modules).collect()
    }

    /// Which of these results do not fit the branch, and which may not. For `differing` see [`Comparison`].
    ///
    /// They can be made from files of any package, and no `package.json` tells from which. A time only proves something if it
    /// is that of the very source: git gives a new one to all that it writes, and no build writes again what stays the same.
    fn judge_others(
        &self,
        others: Vec<(PathBuf, Origin)>,
        differing: &[(PathBuf, i128)],
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        // Most files that git does not know are notes and data.
        let untracked: HashSet<&PathBuf> = self.model.untracked.iter().chain(self.own.unwrap_or_default()).collect();
        let newest = |has_part: &dyn Fn(&PathBuf) -> bool| {
            differing.iter().filter(|(path, _)| has_part(path)).map(|(_, time)| *time).max().unwrap_or(i128::MIN)
        };
        let changed = Origin::ALL.map(|origin| {
            let needed = newest(&|path| origin.needs(path));
            (needed, needed.max(newest(&|path| origin.may_need(path) && !untracked.contains(path))))
        });
        let (mut unfit, mut doubtful) = (Vec::new(), Vec::new());
        for (path, origin) in others {
            let place = self.repo.main.join(&path);
            let source = self.model.index.as_ref().and_then(|index| source_of(index, &path));
            let is_known = source.is_some() || policy::is_generated_code(&place);
            let (origin, time) = source.unwrap_or((origin, i128::MIN));
            let (needed, possible) = changed[origin as usize];
            // There may be many files in it.
            let made = LazyCell::new(|| newest_file(&place).0);
            let is_older = |time: i128| time == OTHER || (time > i128::MIN && *made < time);
            if is_known && (is_older(needed.max(time)) || *made >= self.since) {
                unfit.push(path);
            } else if is_older(possible) {
                // Somebody may have installed it, or it is data. Or what differs has no part in it.
                doubtful.push(path);
            }
        }
        (unfit, doubtful)
    }
}

/// The file beside a native module that it was surely compiled from, if git tracks one: what it is, and when it was changed.
/// For `price.cpython-315-darwin.so` this can be `price.c` or `price.py`, for `libprice.dylib` only the first one.
pub(super) fn source_of(index: &Index, module: &Path) -> Option<(Origin, i128)> {
    // In other languages, a file of this name often describes a library that comes from elsewhere, as headers do.
    const LANGUAGES: [&str; 7] = ["c", "cc", "cpp", "cxx", "m", "mm", "pyx"];
    if !policy::is_module(module) {
        return None;
    }
    let name = file_name(module);
    let stem = name.split('.').next().unwrap_or_default();
    let time = |stem: &str, extension: &str| {
        let entry = index.find(&to_git(&module.with_file_name(format!("{stem}.{extension}"))))?;
        Some(index.mtime(entry))
    };
    let short = stem.strip_prefix("lib").unwrap_or(stem);
    let native = LANGUAGES.iter().flat_map(|extension| [time(stem, extension), time(short, extension)]);
    // Python takes the module instead of the script. A library with another extension can be one that the script loads.
    let is_for_python = module.extension().is_some_and(|extension| extension == "pyd" || extension == "so");
    let script = || Some((Origin::Python, time(stem, "py").filter(|_| is_for_python)?));
    native.flatten().max().map(|time| (Origin::Native, time)).or_else(script)
}

/// Absolute paths in a checkout as paths relative to its top.
pub(super) fn relative<'a>(top: &Path, paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    paths.into_iter().filter_map(|path| path.strip_prefix(top).ok()).map(Path::to_path_buf).collect()
}

/// Time of the newest file in a build result, apart from caches in it and records of a compiler, which it also writes after
/// a mere check of types. These records come second.
fn newest_file(path: &Path) -> (i128, Vec<PathBuf>) {
    let Ok(own) = fsx::meta(path) else {
        return (i128::MIN, Vec::new());
    };
    if own.kind != Kind::Dir {
        return (own.mtime, Vec::new());
    }
    let caches = policy::caches_inside(path);
    let (newest, records) = (AtomicI64::new(i64::MIN), Mutex::new(Vec::new()));
    fsx::walk(path, |path, item| {
        if policy::is_build_record(path) {
            par::lock(&records).push(path.to_path_buf());
        } else if item.meta.kind == Kind::File && !is_unrelated(path) {
            newest.fetch_max(i64::try_from(item.meta.mtime).unwrap_or(i64::MAX), Ordering::Relaxed);
        }
        !caches.iter().any(|cache| cache == path)
    });
    (newest.into_inner().into(), records.into_inner().unwrap_or_default())
}

/// The directory for which TypeScript has written a record, and when it has found last that everything in there is right.
/// If there is nothing to change, it only writes the record again.
fn last_check(record: &Path) -> Option<(PathBuf, i128)> {
    // With these, it has not written everything: it was only to check the types, or something else writes the scripts.
    const EXCEPT: [&str; 3] = ["\"affectedFilesPendingEmit\"", "\"changeFileSet\"", "\"emitDeclarationOnly\":true"];
    let text = fs::read_to_string(record).ok().filter(|text| !EXCEPT.iter().any(|part| text.contains(part)))?;
    let (_, dir) = text.split_once("\"outDir\":\"")?;
    let dir = normalize(&record.with_file_name(dir.split('"').next()?));
    Some((dir, fsx::meta(record).ok()?.mtime))
}

/// Whether a file has nothing to do with builds: our own settings, and what the Finder writes when somebody looks into a
/// directory.
fn is_unrelated(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == config::FILE || name == ".DS_Store")
}

impl Comparison {
    /// `None` if git uses a format for the main checkout that we do not read.
    fn new(judge: &Judge) -> Option<Self> {
        let main = &judge.repo.main;
        let main_index = judge.model.index.as_ref()?;
        let mut packages = HashMap::from([(PathBuf::new(), TOP)]);
        for path in main_index.entries().iter().map(|entry| main_index.path(entry)) {
            if let Some(dir) = path.strip_suffix(b"/package.json") {
                let number = packages.len();
                packages.entry(from_git(dir)).or_insert(number);
            }
        }
        let mut comparison = Self {
            own: vec![i128::MIN; packages.len()],
            users: users(main, &packages, |dir| main_index.repository_of(dir)),
            packages,
            differing: Vec::new(),
        };

        let mut changed = edited(main_index, main, judge.top);
        if judge.own.is_some() {
            // Nothing in the main checkout was built from these, so it does not matter when somebody has written them.
            changed.extend(edited(judge.index, judge.top, main).into_iter().filter(|(_, time)| *time == OTHER));
        }
        changed.extend(index::differences(main_index, judge.index).into_iter().map(|path| (path, OTHER)));
        for entry in main_index.entries() {
            let path = from_git(main_index.path(entry));
            if !changed.contains_key(&path) {
                comparison.add(&path, main_index.mtime(entry), false);
            }
        }
        for (path, time) in &changed {
            comparison.add(path, *time, true);
        }
        for path in judge.model.untracked.iter().chain(judge.own.unwrap_or_default()) {
            // At the top, files that git does not know are notes and the like. Nothing that reads whole directories reads
            // this one.
            comparison.add(path, OTHER, path.parent() != Some(Path::new("")));
        }
        // Their values can be part of a build result.
        for path in judge.model.ignored.iter().filter(|path| dotenv::is_env_file(&file_name(path))) {
            if let Ok(meta) = fsx::meta(&main.join(path)) {
                comparison.add(path, meta.mtime, false);
            }
        }
        Some(comparison)
    }

    /// Takes a file into account that was changed at a time, or that is an [`OTHER`] one.
    fn add(&mut self, path: &Path, time: i128, is_differing: bool) {
        if is_unrelated(path) {
            return;
        }
        if is_differing {
            self.differing.push((path.to_path_buf(), time));
        }
        let package = self.package_of(path);
        self.own[package] = time.max(self.own[package]);
    }

    /// The number of the package that a file belongs to.
    fn package_of(&self, path: &Path) -> usize {
        path.ancestors().skip(1).find_map(|dir| self.packages.get(dir)).copied().unwrap_or(TOP)
    }

    /// For each package, the times of the newest files from which its results can have been made: its own files, those of
    /// packages inside of it and of all that it uses, and those outside of packages, which are settings for all.
    fn newest_inputs(&self) -> Vec<i128> {
        let mut newest = self.own.clone();
        for (dir, package) in &self.packages {
            for above in dir.ancestors().skip(1).filter_map(|dir| self.packages.get(dir)) {
                newest[*above] = newest[*above].max(self.own[*package]);
            }
        }
        let Some(users) = &self.users else {
            return vec![newest[TOP]; newest.len()];
        };
        // Whoever gets the latest time first cannot get a later one, so every package is visited once.
        let mut order: Vec<(i128, usize)> = newest.iter().copied().zip(0..).collect();
        order.sort_unstable_by_key(|(time, _)| Reverse(*time));
        let mut is_done = vec![false; newest.len()];
        for (time, package) in order {
            let mut open = vec![package];
            while let Some(package) = open.pop() {
                if !std::mem::replace(&mut is_done[package], true) {
                    newest[package] = time;
                    open.extend(&users[package]);
                }
            }
        }
        newest.into_iter().map(|time| time.max(self.own[TOP])).collect()
    }
}

/// Files in the checkout at `top` that somebody has written since git has looked at them, and when: [`OTHER`] if they may
/// not be what the index says. `other` is the checkout that it is compared with.
fn edited(index: &Index, top: &Path, other: &Path) -> HashMap<PathBuf, i128> {
    let found = Mutex::new(HashMap::new());
    // The files of a submodule are entries themselves. If only the submodule is one, it has no files, or we do not know them.
    let is_empty = |entry: &Entry| {
        let is_submodule = index.mode(entry) & 0o170_000 == 0o160_000;
        is_submodule && !fsx::exists(&top.join(from_git(index.path(entry))).join(".git"))
    };
    par::run(par::io_threads(), index.entries().chunks(512).collect(), |entries, _| {
        for entry in entries.iter().filter(|entry| !is_empty(entry) && !index.is_untouched(entry, top)) {
            let path = from_git(index.path(entry));
            // Sparse checkouts have only a part of the files.
            let is_left_out = index.is_hidden(entry) && ![top, other].iter().any(|top| fsx::exists(&top.join(&path)));
            if !is_left_out {
                let meta = fsx::meta(&top.join(&path)).ok().filter(|_| index.is_clean(entry, top));
                par::lock(&found).insert(path, meta.map_or(OTHER, |meta| meta.ctime));
            }
        }
    });
    found.into_inner().unwrap_or_default()
}

/// For each package, those that name it among their dependencies. A package whose description we cannot read may use
/// everything. `None` in a repository without workspaces, where a package can use others without naming them.
fn users<'a>(
    main: &Path,
    packages: &HashMap<PathBuf, usize>,
    repository_of: impl Fn(&Path) -> &'a Path,
) -> Option<Vec<Vec<usize>>> {
    let read = |dir: &Path| -> Option<Value> {
        serde_json::from_slice(&fs::read(main.join(dir).join("package.json")).ok()?).ok()
    };
    let has_workspaces = read(Path::new("")).is_some_and(|manifest| manifest.get("workspaces").is_some())
        || fsx::exists(&main.join("pnpm-workspace.yaml"));
    if !has_workspaces {
        return None;
    }
    let inside = packages.iter().filter(|(_, package)| **package != TOP);
    let manifests: Vec<(&PathBuf, usize, Option<Value>)> =
        inside.map(|(dir, package)| (dir, *package, read(dir))).collect();
    let mut names: HashMap<&str, Vec<usize>> = HashMap::new();
    for (_, package, manifest) in &manifests {
        if let Some(name) = manifest.as_ref().and_then(|manifest| manifest.get("name")?.as_str()) {
            names.entry(name).or_default().push(*package);
        }
    }
    let mut users = vec![Vec::new(); packages.len()];
    for (dir, package, manifest) in &manifests {
        let Some(manifest) = manifest else {
            users[TOP].push(*package);
            continue;
        };
        let kinds = ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"];
        for (name, version) in kinds.iter().filter_map(|kind| manifest.get(kind)?.as_object()).flatten() {
            // Instead of a number, this can be `link:../ui` or `workspace:@shop/ui@*`.
            let place = version.as_str().and_then(|version| version.split_once(':')).map_or("", |(_, place)| place);
            let other_name = place.rsplit_once('@').map_or(place, |(name, _)| name);
            let named = [name.as_str(), other_name].into_iter().filter_map(|name| names.get(name)).flatten();
            let placed = packages.get(&normalize(&dir.join(place))).filter(|_| !place.is_empty());
            named.chain(placed).for_each(|used| users[*used].push(*package));
        }
    }
    let mut repositories = vec![Path::new(""); packages.len()];
    for (dir, package) in packages {
        repositories[*package] = repository_of(dir);
    }
    for (repository, users) in repositories.iter().zip(&mut users) {
        // Workspaces seldom include a submodule. Then only its own packages name each other, and whoever else uses one of
        // them takes its files by their paths.
        if *repository != Path::new("") && users.iter().all(|user| repositories[*user] == *repository) {
            *users = (0..repositories.len()).collect();
        }
    }
    Some(users)
}

/// The build results among the ignored paths of a checkout, and what tools have written down about them.
pub(super) fn among(top: &Path, ignored: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for path in ignored {
        let place = top.join(path);
        if class_of(&place) == Class::Output {
            found.push(path.clone());
        }
        let mut inside = policy::outputs_inside(&place);
        // Without those of projects that only check types, so that nothing was built.
        inside.extend(policy::records_inside(&place).into_iter().filter(|record| class_of(record) == Class::Output));
        found.extend(relative(top, &inside));
    }
    found
}

/// An address in a build result that has one of these ports. `known` are addresses in the settings, whose hosts can be
/// unusual ones.
pub(super) fn address_in(output: &Path, ports: &BTreeMap<u16, u16>, known: &BTreeSet<String>) -> Option<String> {
    let usual = ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:"];
    let others = known.iter().filter_map(|address| Some(&address[..=address.rfind(':')?]));
    let hosts: BTreeSet<&str> = usual.into_iter().chain(others).collect();
    let finders: Vec<_> = hosts.into_iter().map(|host| (host, memchr::memmem::Finder::new(host))).collect();
    let find_in = |path: &Path| {
        let text = fs::read(path).ok()?;
        let port_at = |start: usize| {
            let digits = text[start..].split(|byte| !byte.is_ascii_digit()).next()?;
            std::str::from_utf8(digits).ok()?.parse().ok().filter(|port| ports.contains_key(port))
        };
        finders.iter().find_map(|(host, finder)| {
            let port = finder.find_iter(&text).find_map(|at| port_at(at + host.len()))?;
            Some(format!("{host}{port}"))
        })
    };
    if fsx::meta(output).is_ok_and(|meta| meta.kind == Kind::File) {
        return find_in(output);
    }
    let caches = policy::caches_inside(output);
    let found = Mutex::new(None);
    fsx::walk(output, |path, item| {
        if par::lock(&found).is_some() || caches.iter().any(|cache| cache == path) {
            return false;
        }
        if item.meta.kind == Kind::File
            && item.meta.size < 32 << 20
            && let Some(address) = find_in(path)
        {
            *par::lock(&found) = Some(address);
        }
        true
    });
    found.into_inner().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{repo, write};

    const WORKSPACES: &str = r#"{"workspaces": ["*"]}"#;

    /// Which packages have outdated results after a change in `changed`. The packages are given by their directories and
    /// descriptions.
    fn outdated(top: &str, packages: &[(&str, &str)], changed: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("package.json", top)]);
        let mut numbers = HashMap::from([(PathBuf::new(), TOP)]);
        for (name, description) in packages {
            write(dir.path(), &[(&format!("{name}/package.json"), description)]);
            numbers.insert(PathBuf::from(name), numbers.len());
        }
        let own = vec![0; numbers.len()];
        let repository_of = |dir: &Path| Path::new(if dir.starts_with("vendor") { "vendor" } else { "" });
        let users = users(dir.path(), &numbers, repository_of);
        let mut comparison = Comparison { packages: numbers, own, users, differing: Vec::new() };
        comparison.add(&Path::new(changed).join("index.ts"), OTHER, true);
        let newest = comparison.newest_inputs();
        let is_outdated = |(at, _): &(usize, &(&str, &str))| newest[at + 1] == OTHER;
        packages.iter().enumerate().filter(is_outdated).map(|(_, (name, _))| (*name).to_owned()).collect()
    }

    #[test]
    fn a_change_reaches_all_that_depend_on_it() {
        let packages = [
            ("a", r#"{"name": "a", "dependencies": {"b": "*"}}"#),
            ("b", r#"{"name": "b", "devDependencies": {"c": "*"}}"#),
            // They depend on each other.
            ("c", r#"{"name": "c", "peerDependencies": {"a": "*"}}"#),
            ("d", r#"{"name": "d", "dependencies": {"left-pad": "*", "b": "*"}}"#),
            ("e", r#"{"name": "e"}"#),
        ];
        assert_eq!(outdated(WORKSPACES, &packages, "c"), ["a", "b", "c", "d"]);
        assert_eq!(outdated(WORKSPACES, &packages, "d"), ["d"]);
        assert_eq!(outdated(WORKSPACES, &packages, "e"), ["e"]);
        assert_eq!(outdated(WORKSPACES, &packages, ""), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn all_may_use_a_package_in_a_submodule_that_nobody_outside_of_it_names() {
        let web = r#"{"name": "web", "dependencies": {"ui": "link:../vendor/ui"}}"#;
        let packages = [
            ("vendor/ui", r#"{"name": "ui"}"#),
            ("vendor/api", r#"{"name": "api"}"#),
            ("vendor/core", r#"{"name": "core", "devDependencies": {"plugin": "*"}}"#),
            ("vendor/plugin", r#"{"name": "plugin", "peerDependencies": {"core": "*"}}"#),
            ("web", web),
            ("docs", "{}"),
        ];
        assert_eq!(outdated(WORKSPACES, &packages, "vendor/ui"), ["vendor/ui", "web"]);
        for package in ["vendor/api", "vendor/core"] {
            assert_eq!(outdated(WORKSPACES, &packages, package), packages.map(|(dir, _)| dir), "{package}");
        }
    }

    #[test]
    fn a_package_can_have_another_name_or_a_place_where_it_is_used() {
        for version in ["workspace:@shop/ui@*", "npm:@shop/ui@1.0.0", "link:../ui", "file:../ui"] {
            let web = format!(r#"{{"name": "web", "dependencies": {{"theirs": "{version}"}}}}"#);
            let packages = [("ui", r#"{"name": "@shop/ui"}"#), ("web", &web), ("docs", "{}")];
            assert_eq!(outdated(WORKSPACES, &packages, "ui"), ["ui", "web"], "{version}");
        }
    }

    #[test]
    fn without_results_files_are_only_compared_for_a_build_directory_of_cargo() {
        let dir = repo(&[("Cargo.toml", "[workspace]")]);
        write(dir.path(), &[("src/lib.rs", "")]);
        let repo = Repo::find(dir.path()).unwrap();
        let model = Model::read(&repo, repo.index_of(&repo.main)).unwrap();
        let (top, index) = (&*repo.main, model.index.as_ref().unwrap());
        for (has_cargo, differing) in [(false, vec![]), (true, vec![Path::new("src").join("lib.rs")])] {
            let judge = Judge { repo: &repo, model: &model, top, index, since: 0, own: None, has_cargo };
            assert_eq!(judge.decide().differing, differing);
        }
    }

    #[test]
    fn nothing_is_built_from_our_settings_or_files_of_the_finder() {
        let packages = HashMap::from([(PathBuf::new(), TOP)]);
        let mut comparison = Comparison { packages, own: vec![0], users: None, differing: Vec::new() };
        for name in ["agentree.toml", "src/.DS_Store"] {
            comparison.add(Path::new(name), OTHER, true);
        }
        assert_eq!(comparison.newest_inputs(), [0]);
    }

    #[test]
    fn a_result_is_as_new_as_what_was_built() {
        const SECOND: i128 = 1_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        // Later, somebody has looked into the directory, and a compiler has checked the types.
        let files = ["index.js", ".DS_Store", "app.tsbuildinfo"].map(|name| (name, ""));
        write(dir.path(), &files);
        for ((name, _), time) in files.iter().zip(1..) {
            fsx::set_mtime(&dir.path().join(name), time * SECOND).unwrap();
        }
        assert_eq!(newest_file(dir.path()), (SECOND, vec![dir.path().join("app.tsbuildinfo")]));
    }

    #[test]
    fn where_nothing_says_what_a_package_uses_it_may_use_everything() {
        let packages = [("a", "{}"), ("b", "{}"), ("c", "{")];
        assert_eq!(outdated(WORKSPACES, &packages, "a"), ["a", "c"]);
        assert_eq!(outdated("{}", &packages, "a"), ["a", "b", "c"]);
    }
}
