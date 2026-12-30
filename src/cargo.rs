//! Repairs a copied Cargo build directory, and finds one that all checkouts would use.
//!
//! Cargo does not notice that a checkout has moved. Whatever has the old path compiled in, such as an
//! integration test that starts `env!("CARGO_BIN_EXE_…")`, would keep running the programs of the
//! original and report success. We make Cargo forget exactly those units, so that it builds them again.
//!
//! The compiler lists the variables that a unit has read, and most paths get into programs that way. Macros
//! can bring in a path without telling anybody, so the programs themselves are searched as well.

use crate::dotenv::Variables;
use crate::fsx::{self, Kind};
use crate::index::Index;
use crate::par;
use crate::path::{file_name, from_git, leads_into, normalize};
use crate::policy::{Class, class_of, is_one_of};
use crate::relocate::{self, Needles};
use crate::trace::note;
use crate::{compiled, env, shell};
use anyhow::Result;
use memchr::memmem;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What Cargo writes into every build directory at the end of the first build.
const RECORD: &str = ".rustc_info.json";
/// A file that Cargo writes into a build directory if it has made the directory itself, and we if we have. Without it,
/// `cargo clean` can refuse to delete the directory. Programs for backups leave out what has such a file.
pub const TAG: (&str, &str) = (
    "CACHEDIR.TAG",
    "Signature: 8a477f597d28d172789f06886806bc55\n# This is a cache directory that is used by cargo.\n",
);
/// Crates whose macros read files or values from `.env` without telling the compiler.
const SECRETIVE: [&str; 5] = ["automod", "dotenv_codegen", "dotenvy_macro", "include_dir", "rust_embed"];
/// Files of these kinds are inputs of a compiler. Their names get into programs for debuggers and messages.
const SOURCES: [&str; 39] = [
    "asm", "c", "c++", "cc", "cpp", "cppm", "cu", "cuh", "cxx", "f", "f03", "f08", "f90", "f95", "for", "go", "h",
    "hh", "hpp", "hxx", "icc", "inc", "inl", "ipp", "ixx", "l", "ll", "m", "mm", "pyx", "rs", "s", "sv", "swift",
    "tcc", "tpp", "v", "y", "yy",
];
/// Inputs and by-products of the linker.
const LINKED: [&str; 7] = ["a", "lib", "o", "obj", "pdb", "rlib", "rmeta"];
/// Programs are read in pieces of this size.
const PIECE: usize = 4 << 20;
/// So much of a piece is read again with the next one. A path with what follows it must fit.
const OVERLAP: usize = 8 << 10;
/// What code for link-time optimization begins with, first on macOS and then elsewhere.
const PACKED: [&[u8]; 2] = [b"\xde\xc0\x17\x0b", b"BC\xc0\xde"];

/// Where Cargo puts what it builds, and the parts of which it makes that: the variables that say so, beginning with the
/// one that counts most, and the name in its settings.
const PLACES: [(&[&str], &str); 2] =
    [(&["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"], "target-dir"), (&["CARGO_BUILD_BUILD_DIR"], "build-dir")];
/// What Cargo makes in a build directory beside the directories of profiles, and in those.
const PARTS: [&str; 8] = [".fingerprint", "build", "deps", "doc", "examples", "incremental", "package", "tmp"];

/// Something that Cargo builds: a library, a program, or the run of a build script.
struct Unit {
    /// The build directory that it is in.
    root: PathBuf,
    /// The directory by which Cargo remembers that the unit is up to date.
    memory: PathBuf,
    /// What the compiler wrote about its inputs. Empty for the run of a build script.
    inputs: Vec<u8>,
    /// Files that the compiler has read, beginning with the one that is the root of the crate. Where they are now.
    sources: Vec<PathBuf>,
    /// Cargo's own list of the same files, by which it finds out whether one has changed.
    record: Vec<u8>,
    /// Programs and libraries.
    outputs: Vec<PathBuf>,
    /// The directory of the run of a build script, with `out` and what else Cargo knows about it.
    run: Option<PathBuf>,
    /// The name by which others in the same build directory refer to this unit.
    id: Option<u64>,
    uses: Vec<u64>,
    is_secretive: bool,
}

/// The part of a memory that we need.
#[derive(serde::Deserialize)]
struct Fingerprint {
    #[serde(default)]
    deps: Vec<(u64, String, bool, u64)>,
}

/// Whether a directory is a build directory of Cargo, or a cache with one in it. A link to one is not: it belongs to all
/// who have such a link.
pub fn is_target(dir: &Path) -> bool {
    // Tools such as cargo-llvm-cov put a build directory of their own into the usual one, which may not be in use.
    let has_inner = || class_of(dir) == Class::Cache && directories(dir).iter().any(|dir| is_marked(dir));
    fsx::is_within(dir, Path::new(RECORD)) && (is_marked(dir) || has_inner())
}

/// Whether Cargo has marked a directory as its own.
fn is_marked(dir: &Path) -> bool {
    // Many tools leave such a tag in their caches. In a build directory, it is there from the beginning.
    let tag = || fs::read(dir.join(TAG.0)).unwrap_or_default();
    fsx::exists(&dir.join(RECORD)) || memmem::find(&tag(), b"by cargo").is_some()
}

/// The directories of the workspaces in a repository, relative to its top, which are built in one of the checkouts `tops`.
/// The first one is as near to the top as any other, and in a submodule only if all are.
pub fn workspaces(index: &Index, tops: &[&Path]) -> Vec<PathBuf> {
    let entries = index.entries().iter().filter(|entry| !index.is_skipped(entry));
    let paths = entries.map(|entry| index.path(entry));
    let manifests = paths.filter(|path| *path == b"Cargo.toml" || path.ends_with(b"/Cargo.toml"));
    let dirs = manifests.filter_map(|path| Some(from_git(path).parent()?.to_path_buf()));
    // Without a lockfile, a crate below the top is part of a workspace, or a test case that nobody builds.
    let has_lockfile = |dir: &Path| tops.iter().any(|top| fsx::exists(&top.join(dir).join("Cargo.lock")));
    let mut found: Vec<PathBuf> = dirs.filter(|dir| dir.as_os_str().is_empty() || has_lockfile(dir)).collect();
    found.sort_by_key(|dir| (index.is_in_submodule(dir), dir.components().count()));
    found
}

/// Whether all checkouts would build in the directory `place`. `top` is one of them.
fn is_common(place: &Path, top: &Path) -> bool {
    // With such a word in its name, every checkout has a directory of its own. Cargo or a shell replaces it.
    let has = |word: &str| place.to_string_lossy().contains(word);
    !place.starts_with(top) && !["{workspace-path-hash}", "$", "`"].into_iter().any(has) && !leads_into(top, place)
}

/// Which of the variables `given` lead Cargo to a directory in which all checkouts would build. `top` is one of them.
pub fn leading_out<'a>(given: &'a Variables, top: &'a Path) -> impl Iterator<Item = &'static str> + 'a {
    let names = PLACES.into_iter().flat_map(|(names, _)| names).copied();
    let leads_out = |place: &String| !place.is_empty() && is_common(&normalize(&top.join(place)), top);
    names.filter(move |name| given.get(*name).is_some_and(leads_out))
}

/// The directories outside of `top` into which Cargo puts what it builds in `workspace`, each with the variable that can
/// lead it elsewhere. `variable` returns those of the environment.
pub fn places_outside(
    top: &Path,
    workspace: &Path,
    variable: impl Fn(&str) -> Option<String>,
) -> Vec<(&'static str, PathBuf)> {
    let home = variable("CARGO_HOME").map_or_else(|| shell::home().join(".cargo"), PathBuf::from);
    // The nearest settings count most. Relative paths in them begin beside their directory.
    let read = |dir: PathBuf| {
        let text = ["config", "config.toml"].iter().find_map(|name| env::read(&dir.join(name)))?;
        Some((dir.parent()?.to_path_buf(), toml::from_str(&text).ok()?))
    };
    let dirs = workspace.ancestors().map(|dir| dir.join(".cargo")).chain([home.clone()]);
    let settings: Vec<(PathBuf, toml::Table)> = dirs.filter_map(read).collect();
    let full = |from: &Path, place: &str| {
        let place = place.replace("{cargo-cache-home}", &home.to_string_lossy());
        from.join(place.replace("{workspace-root}", &workspace.to_string_lossy()))
    };
    let find = |(variables, key): (&'static [&str], &str)| {
        let own = || variables.iter().find_map(|name| Some(full(workspace, &variable(name)?)));
        let set =
            |(from, settings): &(PathBuf, toml::Table)| Some(full(from, settings.get("build")?.get(key)?.as_str()?));
        let place = normalize(&own().or_else(|| settings.iter().find_map(set))?);
        is_common(&place, top).then_some((*variables.first()?, place))
    };
    PLACES.into_iter().filter_map(find).collect()
}

/// Makes a copied or moved build directory right for its new place. `original` is the one it was copied
/// from, if it still exists: reading that is faster, because its files are more likely to be in memory.
///
/// `differing` are files, relative to `top`, that are not the same as in the checkout where the directory
/// comes from.
pub fn repair(
    needles: &Needles,
    target: &Path,
    original: Option<&Path>,
    top: &Path,
    differing: &[PathBuf],
) -> Result<()> {
    let rewritten = rewrite_texts(needles, target)?;
    let units = units(target);
    // If Cargo has done the same in two build directories, the units have the same numbers.
    let numbered = units.iter().enumerate().filter_map(|(at, unit)| Some(((&unit.root, unit.id?), at)));
    let by_id: HashMap<(&PathBuf, u64), usize> = numbered.collect();
    let uses = |at: usize| {
        let used = units[at].uses.iter().filter_map(|id| by_id.get(&(&units[at].root, *id)));
        used.copied().collect::<Vec<_>>()
    };
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); units.len()];
    for at in 0..units.len() {
        for used in uses(at) {
            users[used].push(at);
        }
    }

    let is_own = |at: &usize| units[*at].is_own(top, target);
    let is_known = |at: &usize| {
        let unit = &units[*at];
        let reads_new_text = unit.sources.iter().any(|source| rewritten.contains(source));
        // Files outside of the workspace have their full path there, so Cargo would look at those of the original.
        let looks_elsewhere = needles.occur_in(&unit.record);
        unit.is_secretive || looks_elsewhere || mentions_path(needles, &unit.inputs) || reads_new_text
    };
    let known: Vec<usize> = (0..units.len()).filter(is_known).collect();
    // Cargo builds all of these again, so it does not matter what is in them now.
    let mut rebuilt = HashSet::new();
    let mut open = known.clone();
    while let Some(at) = open.pop() {
        if rebuilt.insert(at) {
            open.extend(&users[at]);
        }
    }
    let own_crates = (0..units.len()).filter(|at| !rebuilt.contains(at) && is_own(at));
    let is_own_run = |at: &usize| units[*at].run.is_some() && uses(*at).iter().any(is_own);
    let unsure: Vec<usize> = own_crates.chain((0..units.len()).filter(is_own_run)).collect();
    // The build directory as it was before.
    let old = needles.root().join(target.strip_prefix(top).unwrap_or(target));
    let source_of = |file: &Path| original.and_then(|original| same_file(original, target, file));
    for at in known.iter().chain(&leaking(needles, &units, unsure, &old, source_of)) {
        units[*at].forget("depends on the old path")?;
    }
    forget_outdated_units(&units, top, differing)
}

/// Which of the units `among` have the old path in what was built, in the directory that was called `target` then.
/// `source_of` returns the file from which one was copied.
fn leaking(
    needles: &Needles,
    units: &[Unit],
    among: Vec<usize>,
    target: &Path,
    source_of: impl Fn(&Path) -> Option<PathBuf> + Sync,
) -> Vec<usize> {
    // What follows the old path in the names of generated sources. The compiler was given these in full, and they occur in
    // messages. In those of older compilers, they have no end.
    let root = needles.root().as_os_str().len();
    let sources = units.iter().flat_map(|unit| names(&unit.inputs)).filter(|name| name.ends_with(b".rs"));
    let generated: HashSet<Vec<u8>> =
        sources.filter(|name| from_git(name).starts_with(target)).map(|name| name[root..].to_vec()).collect();
    let is_harmless = |rest: &[u8], own_name: &str| {
        let text = rest.split(|b| *b == 0).next().unwrap_or(rest);
        // A program for Windows says where its description for debuggers is, and a library for macOS where it is itself.
        // What is linked to a library looks for it there, but only the compiler loads one with a hash in its name.
        let name = Path::new(own_name);
        let is_of_linker = text.ends_with(name.with_extension("pdb").as_os_str().as_encoded_bytes())
            || own_name.ends_with(".dylib") && hash_of(name).is_some() && text.ends_with(own_name.as_bytes());
        // For debuggers, the compiler writes down the directory in which it works, and then its own name.
        let is_of_compiler = rest.starts_with(b"clang LLVM (");
        is_of_linker || is_of_compiler || generated.iter().any(|name| rest.starts_with(name))
    };
    let found = Mutex::new(Vec::new());
    par::run(par::io_threads(), among, |at, _| {
        let run = units[at].run.as_ref();
        let written = run.map_or_else(|| units[at].outputs.clone(), |run| files_below(&run.join("out")));
        let has_path = |file: &PathBuf| {
            // What we know about Rust's compiler does not explain anything that a build script has written.
            let is_harmless = |rest: &[u8], own_name: &str| run.is_none() && is_harmless(rest, own_name);
            search(needles, source_of(file).as_ref().unwrap_or(file), is_harmless).unwrap_or(true)
        };
        if written.iter().any(has_path) {
            par::lock(&found).push(at);
        }
    });
    found.into_inner().unwrap_or_default()
}

/// Makes Cargo build packages again that have other files than when they were built, if Cargo does not know
/// that they use those: macros can read whole directories, for example to compile migrations in.
///
/// `differing` are paths relative to `top`.
pub fn forget_outdated(target: &Path, top: &Path, differing: &[PathBuf]) -> Result<()> {
    if differing.iter().any(|path| can_be_input(path)) {
        forget_outdated_units(&units(target), top, differing)?;
    }
    Ok(())
}

fn forget_outdated_units(units: &[Unit], top: &Path, differing: &[PathBuf]) -> Result<()> {
    // The package of a file, and what is right below it on the way to the file, such as `migrations`.
    let place_of = |path: &Path| {
        let mut dirs = path.ancestors().skip(1).take_while(|dir| dir.starts_with(top));
        let package = dirs.find(|dir| dir.join("Cargo.toml").is_file()).unwrap_or(top);
        let part = package.join(path.strip_prefix(package).unwrap_or(path).iter().next().unwrap_or_default());
        (package.to_path_buf(), part)
    };
    let mut affected: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in differing.iter().filter(|path| can_be_input(path)).map(|path| top.join(path)) {
        let (package, part) = place_of(&path);
        // Every project has texts for people that no program contains. They only matter beside a file that a unit has read.
        let is_for_people = is_one_of(&path, &["md"]) && (part == path || part.ends_with("docs"));
        if !is_for_people {
            affected.entry(package).or_default().push(path.clone());
        }
        affected.entry(part).or_default().push(path);
    }
    if affected.is_empty() {
        return Ok(());
    }
    for unit in units {
        let Some(root) = unit.sources.first().filter(|root| root.starts_with(top)) else {
            continue;
        };
        if !fsx::exists(root) {
            // The workspace is not beside the build directory, so we do not know which files the unit is made from.
            unit.forget("may have been built with other files")?;
            continue;
        }
        let sources: HashSet<&PathBuf> = unit.sources.iter().collect();
        // A macro may read the whole package. Where it has read one file elsewhere, it may read others as well.
        let elsewhere = sources.iter().filter(|path| can_be_input(path)).map(|path| place_of(path).1);
        let places = std::iter::once(place_of(root).0).chain(elsewhere);
        let mut files = places.filter_map(|place| affected.get(&place)).flatten();
        if let Some(file) = files.find(|file| !sources.contains(file)) {
            unit.forget(&format!("may have been built with another {}", file.display()))?;
        }
    }
    Ok(())
}

/// Whether a macro may read a file. Cargo itself takes care of Rust sources and manifests.
fn can_be_input(path: &Path) -> bool {
    let extension = path.extension().and_then(OsStr::to_str).unwrap_or_default();
    let is_hidden =
        path.components().next().is_some_and(|first| first.as_os_str().to_string_lossy().starts_with(".git"));
    !is_hidden && !["lock", "rs"].contains(&extension) && !path.ends_with("Cargo.toml")
}

/// Makes Cargo build everything again that reads files or variables without telling.
pub fn forget_secretive(target: &Path) -> Result<()> {
    units(target).iter().filter(|unit| unit.is_secretive).try_for_each(|unit| unit.forget("may read files secretly"))
}

/// Makes Cargo build again what comes from the checkout, but not what the checkout uses from elsewhere.
pub fn forget_own(target: &Path, top: &Path) -> Result<()> {
    units(target)
        .iter()
        .filter(|unit| unit.is_own(top, target))
        .try_for_each(|unit| unit.forget("may have other sources"))
}

/// Programs and libraries at the places where people look for them. Cargo knows whether they are right, but a script or a
/// test that starts `target/debug/shop` does not ask it. If one is missing, Cargo puts it there without compiling.
///
/// Beside each of them Cargo writes a list of its sources, which what a build script has put there does not have.
pub fn programs(target: &Path) -> Vec<PathBuf> {
    let is_program = |path: &PathBuf| is_output(path) && fsx::exists(&path.with_extension("d"));
    let find = |profile: PathBuf| {
        let (known, mut examples): (Vec<_>, Vec<_>) =
            files(&profile.join("examples")).into_iter().partition(|path| hash_of(path).is_some());
        // Before Cargo 1.100, those with a hash in their names were beside them. On Windows there are none, and Cargo would
        // have to compile an example again.
        if known.is_empty() && fsx::exists(&profile.join(".fingerprint")) {
            examples.clear();
        }
        files(&profile).into_iter().chain(examples)
    };
    profiles(target).into_iter().flat_map(find).filter(is_program).collect()
}

/// Whether a file is named like a program or a library.
fn is_output(path: &Path) -> bool {
    path.extension().is_none() || is_one_of(path, &["a", "dll", "dylib", "exe", "lib", "rlib", "so", "wasm"])
}

/// State that the compiler can only use at the path where it was written. It can be a third of all files.
pub fn incremental(target: &Path) -> Vec<PathBuf> {
    profiles(target).into_iter().map(|profile| profile.join("incremental")).filter(|dir| fsx::exists(dir)).collect()
}

/// Links in a build directory behind which Cargo builds, and which lead out of a copy. What is there belongs to all who
/// have such a link.
pub fn links(target: &Path) -> Vec<PathBuf> {
    let stays = |link: &PathBuf| fs::read_link(link).is_ok_and(|to| to.is_relative()) && leads_into(target, link);
    let is_part = |link: &PathBuf| PARTS.contains(&&*file_name(link));
    // Cargo may not have built there yet.
    let is_empty = |dir: &Path| fs::read_dir(dir).is_ok_and(|mut items| items.next().is_none());
    let has_profile = |dir: &Path| is_profile(dir) || directories(dir).iter().any(|dir| is_profile(dir));
    let is_used = |link: &PathBuf| is_part(link) || has_profile(link) || is_empty(link);
    let used = roots(target).into_iter().flat_map(|dir| items(&dir, Kind::Link)).filter(is_used);
    let parts = profiles(target).into_iter().flat_map(|profile| items(&profile, Kind::Link)).filter(is_part);
    used.chain(parts).filter(|link| !stays(link)).collect()
}

/// Corrects the texts that build scripts have written, and the links that they have made. Returns the changed files. They
/// keep their times, so Cargo does not notice.
fn rewrite_texts(needles: &Needles, target: &Path) -> Result<HashSet<PathBuf>> {
    let profiles = profiles(target);
    // Some put a link beside the programs, so that these find their files.
    let beside = profiles.iter().flat_map(|profile| ["", "deps", "examples"].map(|part| profile.join(part)));
    let links = roots(target).into_iter().chain(beside).flat_map(|dir| items(&dir, Kind::Link));
    let found = Mutex::new(links.map(|link| (link, Kind::Link)).collect::<Vec<_>>());
    for profile in profiles {
        fsx::walk(&profile.join("build"), |path, item| {
            let is_text = item.meta.kind == Kind::File && (is_generated(path) || is_record(path));
            if is_text || item.meta.kind == Kind::Link {
                par::lock(&found).push((path.to_path_buf(), item.meta.kind));
            }
            true
        });
    }
    let mut changed = HashSet::new();
    for (path, kind) in found.into_inner().unwrap_or_default() {
        if kind == Kind::Link {
            fs::read_link(&path).map_or(Ok(()), |target| relocate::redirect(&path, &needles.moved(&target)))?;
        } else if fs::read(&path).is_ok_and(|text| needles.occur_in(&text)) {
            relocate::rewrite(needles, &path)?;
            changed.insert(path);
        }
    }
    Ok(changed)
}

/// Whether a file may be source text that a build script has generated.
fn is_generated(path: &Path) -> bool {
    is_one_of(path, &["h", "json", "rs"]) && path.components().any(|part| part.as_os_str() == "out")
}

/// Whether a file is Cargo's record of what a build script has printed.
fn is_record(path: &Path) -> bool {
    let has_parent = |name: &str| path.parent().is_some_and(|dir| dir.ends_with(name));
    match path.file_name().and_then(OsStr::to_str) {
        Some("root-output") => true,
        Some("stdout") => has_parent("run"),
        Some("output") => !has_parent("out"),
        _ => false,
    }
}

/// Directories such as `target/debug` and `target/x86_64-unknown-linux-gnu/release`, also those of the build
/// directories inside of this one.
fn profiles(target: &Path) -> Vec<PathBuf> {
    roots(target).iter().flat_map(|root| directories(root)).filter(|dir| is_profile(dir)).collect()
}

/// The directories in which those of profiles are: the build directory itself, and one for each system that somebody has
/// built for.
fn roots(target: &Path) -> Vec<PathBuf> {
    let (inner, others): (Vec<_>, Vec<_>) = directories(target).into_iter().partition(|dir| is_marked(dir));
    let mut found: Vec<PathBuf> = inner.iter().flat_map(|dir| roots(dir)).collect();
    // The rest of a cache belongs to other tools.
    if is_marked(target) {
        found.extend(others.into_iter().filter(|dir| !is_profile(dir)));
        found.push(target.to_path_buf());
    }
    found
}

/// Whether Cargo has built in a directory such as `target/debug`. With `build.build-dir`, the parts of programs are
/// elsewhere.
fn is_profile(dir: &Path) -> bool {
    [".fingerprint", "build", ".cargo-lock"].iter().any(|name| fsx::exists(&dir.join(name)))
}

fn directories(dir: &Path) -> Vec<PathBuf> {
    items(dir, Kind::Dir)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    items(dir, Kind::File)
}

fn items(dir: &Path, kind: Kind) -> Vec<PathBuf> {
    let items = fsx::list(dir).unwrap_or_default().into_iter();
    items.filter(|item| item.meta.kind == kind).map(|item| dir.join(item.name)).collect()
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut found = files(dir);
    found.extend(directories(dir).iter().flat_map(|dir| files_below(dir)));
    found
}

fn units(target: &Path) -> Vec<Unit> {
    let base = target.parent().unwrap_or(target);
    // The build directory, memories in it, the files that belong to them, and the directories of runs.
    let mut found: Vec<(PathBuf, PathBuf, Vec<PathBuf>, Option<PathBuf>)> = Vec::new();
    for profile in profiles(target) {
        let root = profile.ancestors().skip(1).find(|dir| is_marked(dir)).unwrap_or(target).to_path_buf();
        // Since Cargo 1.100 every unit has a directory of its own: build/<package>/<hash>/{out,fingerprint}.
        for dir in directories(&profile.join("build")).iter().flat_map(|package| directories(package)) {
            let memory = dir.join("fingerprint");
            if fsx::exists(&memory) {
                let is_run = fsx::exists(&dir.join("run"));
                let outputs = if is_run { Vec::new() } else { files(&dir.join("out")) };
                found.push((root.clone(), memory, outputs, is_run.then_some(dir)));
            }
        }
        // Before, outputs were in deps/<crate>-<hash>, and memories in .fingerprint/<package>-<hash>.
        let memories = directories(&profile.join(".fingerprint"));
        if memories.is_empty() {
            continue;
        }
        let mut by_key: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for file in ["deps", "examples"].iter().flat_map(|dir| files(&profile.join(dir))) {
            // Libraries for other languages, and programs for Windows, are only called like the crate.
            let name = || file_name(&file).split('.').next().unwrap_or_default().to_owned();
            by_key.entry(hash_of(&file).unwrap_or_else(name)).or_default().push(file);
        }
        for memory in memories {
            let dir = profile.join("build").join(file_name(&memory));
            let mut files = files(&dir);
            files.extend(hash_of(&memory).and_then(|hash| by_key.remove(&hash)).unwrap_or_default());
            if files.is_empty() {
                let keys = crates_of(&memory).into_iter().flat_map(|name| [format!("lib{name}"), name]);
                files.extend(keys.filter_map(|key| by_key.get(&key)).flatten().cloned());
            }
            found.push((root.clone(), memory, files, Some(dir).filter(|dir| fsx::exists(&dir.join("out")))));
        }
    }
    let units = Mutex::new(Vec::with_capacity(found.len()));
    par::run(par::io_threads(), found, |(root, memory, files, run), _| {
        let unit = Unit::read(root, memory, files, run, base);
        par::lock(&units).push(unit);
    });
    units.into_inner().unwrap_or_default()
}

/// The names of the crates that a memory is about. For `my-shop` it has a file `lib-my-shop.json`.
fn crates_of(memory: &Path) -> Vec<String> {
    let names = files(memory).into_iter().map(|path| file_name(&path));
    names.filter_map(|name| Some(name.strip_suffix(".json")?.split_once('-')?.1.replace('-', "_"))).collect()
}

/// The hash at the end of a name such as `libshop-0123456789abcdef.rlib`.
fn hash_of(path: &Path) -> Option<String> {
    let (_, end) = path.file_name()?.to_str()?.rsplit_once('-')?;
    let hash = end.split_once('.').map_or(end, |(hash, _)| hash);
    (hash.len() == 16).then(|| hash.to_owned())
}

impl Unit {
    /// `base` is the directory that contains the outermost build directory.
    fn read(root: PathBuf, memory: PathBuf, files: Vec<PathBuf>, run: Option<PathBuf>, base: &Path) -> Self {
        let list = files.iter().find(|path| is_one_of(path, &["d"]));
        let inputs = list.and_then(|path| fs::read(path).ok()).unwrap_or_default();
        // What was only checked does not get into any program.
        let is_library = files.iter().any(|path| is_one_of(path, &["rlib"]));
        let is_part = |path: &PathBuf| is_output(path) || is_library && is_one_of(path, &["rmeta"]);
        let mut unit = Self {
            root,
            sources: list.map_or_else(Vec::new, |list| sources(list, &inputs, base)),
            inputs,
            record: Vec::new(),
            outputs: files.into_iter().filter(is_part).collect(),
            run,
            id: None,
            uses: Vec::new(),
            is_secretive: false,
            memory,
        };
        for path in self::files(&unit.memory) {
            if file_name(&path).starts_with("dep-") {
                unit.record = fs::read(&path).unwrap_or_default();
            } else if is_one_of(&path, &["json"]) {
                let text = fs::read(&path).unwrap_or_default();
                if let Ok(fingerprint) = serde_json::from_slice::<Fingerprint>(&text) {
                    unit.is_secretive |= fingerprint.deps.iter().any(|(_, name, ..)| SECRETIVE.contains(&&**name));
                    unit.uses.extend(fingerprint.deps.iter().map(|(.., id)| id));
                }
            } else if fsx::exists(&path.with_added_extension("json")) {
                let text = fs::read_to_string(&path).unwrap_or_default();
                unit.id = u64::from_str_radix(text.trim(), 16).ok().map(u64::swap_bytes);
            }
        }
        unit
    }

    /// Makes Cargo build the unit again.
    fn forget(&self, reason: &str) -> Result<()> {
        note(|| format!("cargo builds this again: {} {reason}", self.memory.display()));
        fsx::remove(&self.memory)?;
        // As long as there is something from a run, Cargo does not build again what depends on it.
        self.run.as_deref().map_or(Ok(()), fsx::remove)
    }

    /// Whether the unit was compiled from sources in the checkout.
    fn is_own(&self, top: &Path, target: &Path) -> bool {
        self.sources.iter().any(|path| path.starts_with(top) && !path.starts_with(target))
    }
}

/// The files that the compiler names in a list of its inputs, where they are now.
fn sources(list: &Path, text: &[u8], base: &Path) -> Vec<PathBuf> {
    // A list begins with its own name. From that we know where it was made, however often it was moved since.
    let first = memmem::find(text, b": ").map(|end| from_git(&unescape(&text[..end]))).unwrap_or_default();
    let depth = list.strip_prefix(base).map_or(0, |inside| inside.components().count());
    let old = first.ancestors().nth(depth);
    let place = |name: Vec<u8>| {
        // Windows puts this in front of a path whose links were resolved.
        let path = from_git(name.strip_prefix(br"\\?\").unwrap_or(&name));
        // Relative names start at the workspace.
        normalize(&base.join(old.and_then(|old| path.strip_prefix(old).ok()).unwrap_or(&path)))
    };
    names(text).map(place).collect()
}

/// The names in a list of the compiler.
fn names(list: &[u8]) -> impl Iterator<Item = Vec<u8>> {
    // At the end of its list the compiler repeats every file on a line of its own.
    let lines = list.split(|b| *b == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    lines.filter_map(|line| line.strip_suffix(b":")).map(unescape)
}

/// Undoes the escaping of spaces in a list of files for Make.
fn unescape(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    for (at, byte) in path.iter().enumerate() {
        if *byte != b'\\' || path.get(at + 1) != Some(&b' ') {
            out.push(*byte);
        }
    }
    out
}

/// Whether the compiler read an environment variable that contains the old path.
fn mentions_path(needles: &Needles, inputs: &[u8]) -> bool {
    inputs.split(|b| *b == b'\n').filter_map(|line| line.strip_prefix(b"# env-dep:")).any(|variable| {
        if !needles.occur_in(variable) {
            return false;
        }
        // Nearly always used to include a generated file, whose contents are the same in the copy.
        // Without this exception most third-party crates would be built again.
        let Some(dir) = variable.strip_prefix(b"OUT_DIR=") else {
            return true;
        };
        // In values the compiler doubles backslashes.
        let dir = String::from_utf8_lossy(dir).replace(r"\\", r"\");
        !names(inputs).any(|name| name.starts_with(dir.as_bytes()))
    })
}

/// The file in `original` from which `copy`, a file in `target`, was made, if it is still the same.
fn same_file(original: &Path, target: &Path, copy: &Path) -> Option<PathBuf> {
    let source = original.join(copy.strip_prefix(target).ok()?);
    let (a, b) = (fsx::meta(&source).ok()?, fsx::meta(copy).ok()?);
    ((a.size, a.mtime) == (b.size, b.mtime)).then_some(source)
}

/// Whether a program, library or object file has the old path in it as a value that it uses, whatever compiler has made
/// it. No if it cannot be read.
pub fn uses_path(needles: &Needles, program: &Path) -> bool {
    search(needles, program, |rest, _| is_of_linker(rest) || is_source(needles.root(), rest)).unwrap_or(false)
}

/// Whether the old path and what follows it are the name of a source file. Such names occur in messages. They have no
/// end there, so we look which one exists.
fn is_source(root: &Path, rest: &[u8]) -> bool {
    memmem::find_iter(rest, b".").any(|dot| {
        // Some are written in capitals, such as `.C` and `.F90`.
        let is_known = |extension: &&&str| {
            let found = rest[dot + 1..].get(..extension.len());
            found.is_some_and(|found| found.eq_ignore_ascii_case(extension.as_bytes()))
        };
        SOURCES.iter().filter(is_known).map(|extension| &rest[..=dot + extension.len()]).any(|inside| {
            let mut path = root.as_os_str().to_os_string();
            path.push(from_git(inside));
            !inside.iter().any(|b| b.is_ascii_control()) && Path::new(&path).is_file()
        })
    })
}

/// Whether the old path continues like something that linkers write, such as "/src/main.rs/@/shop.1234-cgu.0" and
/// "/target/debug/deps/libshop.rlib(shop.o)".
fn is_of_linker(rest: &[u8]) -> bool {
    let Some(end) = rest.iter().position(|b| *b == 0) else { return false };
    let text = String::from_utf8_lossy(&rest[..end]);
    let extension = text.trim_end_matches(')').rsplit_once('.').map_or("", |(_, extension)| extension);
    text.contains("/@/") || LINKED.contains(&extension)
}

/// Whether a file has the old path in it. `is_harmless` is given what follows the path, and the name of the file. It says
/// whether the program does not use the path, because a compiler or a linker has written it on their own account.
fn search(needles: &Needles, path: &Path, is_harmless: impl Fn(&[u8], &str) -> bool) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let own_name = file_name(path);
    let mut places = Vec::new();
    for program in compiled::programs(&mut file)? {
        places.extend(parts(&mut file, program, &own_name)?);
    }
    for (part, is_description) in places {
        let len = part.end - part.start;
        file.seek(SeekFrom::Start(part.start))?;
        let mut rest = (&mut file).take(len);
        let mut piece: Vec<u8> = Vec::with_capacity(PIECE.min(usize::try_from(len).unwrap_or(PIECE)));
        let mut is_packed = false;
        loop {
            let room = u64::try_from(PIECE - piece.len()).unwrap_or(0);
            let is_last = (&mut rest).take(room).read_to_end(&mut piece)? == 0 || rest.limit() == 0;
            let limit = if is_last { piece.len() } else { piece.len().saturating_sub(OVERLAP / 2) };
            is_packed |= PACKED.iter().any(|magic| piece.starts_with(magic));
            let has_path = |text: &[u8]| {
                let after = |at: usize| &text[at..text.len().min(at + OVERLAP / 2)];
                let is_used =
                    |rest: &[u8]| !(if is_description { is_name(rest) } else { is_harmless(rest, &own_name) });
                let found = needles.ends(text).find(|at| *at <= limit && is_used(after(*at)));
                found.inspect(|at| {
                    note(|| {
                        let text = String::from_utf8_lossy(&after(*at)[..after(*at).len().min(80)]).into_owned();
                        format!("{own_name} has the old path in it, followed by {}", text.escape_debug())
                    });
                });
                found.is_some()
            };
            if has_path(&piece) || is_packed && (1..8).any(|bits| has_path(&unpacked(&piece, bits))) {
                return Ok(true);
            }
            if is_last {
                break;
            }
            // A path that ends behind the limit begins in front of it.
            piece.drain(..limit.saturating_sub(OVERLAP / 2));
        }
    }
    Ok(false)
}

/// Code for link-time optimization as if it began some bits later. Texts begin at any bit there.
fn unpacked(code: &[u8], bits: u32) -> Vec<u8> {
    code.windows(2).map(|pair| (u16::from_le_bytes([pair[0], pair[1]]) >> bits) as u8).collect()
}

/// Whether the old path and what follows it are a name in the description of a library, and not a value that gets into
/// programs. The compiler ends each name with a byte that no text contains.
fn is_name(rest: &[u8]) -> bool {
    rest.iter().find(|b| b.is_ascii_control() || matches!(b, 0xc0 | 0xc1)) == Some(&0xc1)
}

/// The parts of a program that get into memory, see [`compiled::loaded`], and the description that the compiler writes for
/// the crates that use a library. In that are constants, and functions that are compiled only there. Tells of each part
/// whether it is a description.
fn parts(file: &mut File, place: Range<u64>, own_name: &str) -> io::Result<Vec<(Range<u64>, bool)>> {
    if own_name.ends_with(".rmeta") {
        return Ok(vec![(place, true)]);
    }
    let are_linked = ![".bundle", ".node", ".so"].iter().any(|end| own_name.ends_with(end));
    let loaded = |file: &mut File, place: Range<u64>| {
        let parts = compiled::loaded(file, place, are_linked)?;
        Ok::<_, io::Error>(parts.into_iter().map(|part| (part, false)))
    };
    file.seek(SeekFrom::Start(place.start))?;
    let mut magic = [0; 8];
    if place.end - place.start < 8 || file.read_exact(&mut magic).is_err() || &magic != b"!<arch>\n" {
        return Ok(loaded(file, place)?.collect());
    }
    let mut found = Vec::new();
    let (mut at, len) = (place.start + 8, place.end);
    while at + 60 <= len {
        // A header with name and size, then for some systems a long name, then the contents.
        let mut header = [0; 80];
        let have = usize::try_from((len - at).min(80)).unwrap_or(80);
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut header[..have])?;
        let size = std::str::from_utf8(&header[48..58]).ok().and_then(|size| size.trim().parse::<u64>().ok());
        let size = size.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let end = (at + 60).saturating_add(size).min(len);
        if header.starts_with(b"lib.rmeta") || header[60..].starts_with(b"lib.rmeta") {
            found.push((at + 60..end, true));
        } else {
            // On macOS, a long name is in front of the contents, and this says how long it is.
            let name = header.strip_prefix(b"#1/").and_then(|rest| std::str::from_utf8(&rest[..13]).ok());
            let name = name.and_then(|len| len.trim().parse::<u64>().ok()).unwrap_or(0);
            found.extend(loaded(file, (at + 60 + name).min(end)..end)?);
        }
        at = end + size % 2;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    const HASH: &str = "0123456789abcdef";

    /// Repairs a build directory that comes from `/src/shop`.
    fn repair_copy(dir: &tempfile::TempDir) {
        write(dir.path(), &[("target/.rustc_info.json", "")]);
        let needles = Needles::new(Path::new("/src/shop"), Path::new("/src/shop-1"));
        repair(&needles, &dir.path().join("target"), None, dir.path(), &[]).unwrap();
    }

    /// Whether Cargo still remembers a unit with the given inputs and program, in either layout.
    fn remembers(inputs: &str, program: &[u8]) -> [bool; 2] {
        let dir = tempfile::tempdir().unwrap();
        let old = ("target/debug/deps".to_owned(), format!("target/debug/.fingerprint/shop-{HASH}"));
        let new =
            (format!("target/debug/build/shop/{HASH}/out"), format!("target/debug/build/shop/{HASH}/fingerprint"));
        for (outputs, memory) in [&old, &new] {
            write(dir.path(), &[(&format!("{outputs}/it-{HASH}.d"), inputs)]);
            write(dir.path(), &[(&format!("{memory}/test-it"), "00"), (&format!("{memory}/test-it.json"), "{}")]);
            fs::write(dir.path().join(outputs).join(format!("it-{HASH}")), program).unwrap();
        }
        repair_copy(&dir);
        [old.1, new.1].map(|memory| fsx::exists(&dir.path().join(memory)))
    }

    #[test]
    fn a_unit_with_the_old_path_is_forgotten() {
        assert_eq!(remembers("tests/it.rs:\n\n# env-dep:CARGO_MANIFEST_DIR=/src/shop\n", b""), [false, false]);
    }

    /// Cargo calls the files of libraries for other languages like this, and those of programs on Windows.
    #[test]
    fn a_unit_whose_files_have_no_hash_in_their_names_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let memory = format!("target/debug/.fingerprint/my-shop-{HASH}");
        let inputs = "src/lib.rs:\n\n# env-dep:CARGO_MANIFEST_DIR=/src/shop\n";
        write(dir.path(), &[("target/debug/deps/my_shop.d", inputs), (&format!("{memory}/lib-my-shop.json"), "{}")]);
        repair_copy(&dir);
        assert!(!fsx::exists(&dir.path().join(memory)));
    }

    #[test]
    fn a_unit_with_a_path_elsewhere_is_kept() {
        assert_eq!(
            remembers("src/lib.rs:\n\n# env-dep:CARGO_MANIFEST_DIR=/home/me/.cargo/registry/x\n", b""),
            [true, true]
        );
    }

    #[test]
    fn a_unit_that_includes_a_generated_file_is_kept() {
        // The compiler escapes spaces only in names, and backslashes only in values.
        for (name, value) in [
            ("/src/shop/target/x/out/gen.rs", "/src/shop/target/x/out"),
            (r"/src/shop/my\ target/x/out/gen.rs", "/src/shop/my target/x/out"),
            (r"/src/shop\target\x\out/gen.rs", r"/src/shop\\target\\x\\out"),
        ] {
            assert_eq!(remembers(&format!("{name}:\n\n# env-dep:OUT_DIR={value}\n"), b""), [true, true], "{value}");
        }
    }

    #[test]
    fn a_unit_that_only_stores_the_output_directory_is_forgotten() {
        assert_eq!(remembers("src/lib.rs:\n\n# env-dep:OUT_DIR=/src/shop/target/x/out\n", b""), [false, false]);
    }

    #[test]
    fn a_path_from_a_macro_is_found_in_the_program() {
        assert_eq!(remembers("src/lib.rs:\n", b"\0/src/shop/assetscalled unwrap\0"), [false, false]);
    }

    #[test]
    fn paths_from_the_compiler_and_the_linker_do_not_matter() {
        let program = format!("/src/shop/target/x/gen.rscalled unwrap\0/src/shop/target/debug/deps/it-{HASH}.pdb\0");
        assert_eq!(remembers("src/lib.rs:\n/src/shop/target/x/gen.rs:\n", program.as_bytes()), [true, true]);
    }

    #[test]
    fn paths_that_only_look_as_if_they_were_from_the_compiler_are_found() {
        for path in ["", "/src/lib.rs", "/tests/cases/a.c", "/it-0123456789abcdef", "/tests/cases/1abc.pdb"] {
            let program = format!("/src/shop{path}\0");
            // A macro has told the compiler to read the source as well.
            assert_eq!(
                remembers("src/main.rs:\n/src/shop/src/lib.rs:\n", program.as_bytes()),
                [false, false],
                "{path}"
            );
        }
    }

    #[test]
    fn programs_of_other_packages_are_not_searched() {
        let elsewhere =
            if cfg!(windows) { "C:\\Users\\me\\.cargo\\x\\lib.rs:\n" } else { "/home/me/.cargo/x/lib.rs:\n" };
        assert_eq!(remembers(elsewhere, b"/src/shop/assets called"), [true, true]);
    }

    /// One is between two pieces, and one where the second piece begins.
    #[test]
    fn a_path_between_two_pieces_is_found() {
        for place in [PIECE - 5, PIECE - OVERLAP / 2 - 5] {
            let mut program = vec![b'x'; PIECE + OVERLAP];
            program[place..place + 24].copy_from_slice(b"/src/shop/assets called\0");
            assert_eq!(remembers("src/lib.rs:\n", &program), [false, false], "{place}");
        }
    }

    /// The compiler writes the description. Behind each name in it is a byte that no text contains, but not behind a
    /// value.
    #[test]
    fn in_the_description_of_a_library_only_values_count() {
        let member =
            |name: &str, text: &[u8]| [format!("{name:<48}{:<10}\x60\n", text.len()).as_bytes(), text].concat();
        let library = |description: &[u8], code: &[u8]| {
            [b"!<arch>\n", &*member("lib.rmeta/", description), &member("shop.o/", code)].concat()
        };
        let (name, value) = (&b"/src/shop\xc1\0/src/shop/a.rs\xc1"[..], &b"/src/shop/a.txt\0"[..]);
        let cases = [(name, &b"ok"[..], name), (value, b"ok", name), (name, value, name), (name, b"ok", value)];
        for (at, (inside, code, beside)) in cases.into_iter().enumerate() {
            let dir = workspace(library(inside, code), "");
            fs::write(dir.path().join(format!("target/debug/build/lib/{HASH}/out/liblib.rmeta")), beside).unwrap();
            repair_copy(&dir);
            assert_eq!(remembered(&dir), [at == 0, true], "{at}");
        }
    }

    /// Texts can begin at every bit there. If there is something for debuggers in it, the compiler has written the
    /// directory in which it worked, and behind that its own name.
    #[test]
    fn a_path_in_code_for_link_time_optimization_is_found() {
        for bits in 0..8 {
            let code = |text: &str| {
                let text = [&[0], text.as_bytes(), &[0]].concat();
                let pairs = text.windows(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
                let text: Vec<u8> = pairs.map(|pair| (pair >> (8 - bits)) as u8).collect();
                [PACKED[bits % 2], &text].concat()
            };
            for (text, is_kept) in [("/src/shop/a.txt", false), ("/src/shopclang LLVM (rustc version 1.99.1)", true)] {
                let dir = workspace(code(text), "");
                repair_copy(&dir);
                assert_eq!(remembered(&dir), [is_kept, true], "{text} {bits}");
            }
        }
    }

    /// Adds a unit to a build directory. `files` are relative to its own one, and `uses` are the numbers of others.
    fn add(dir: &tempfile::TempDir, unit: &str, number: u64, uses: &[u64], files: &[(&str, &str)]) {
        let deps: Vec<_> = uses.iter().map(|used| serde_json::json!([1, "lib", false, used])).collect();
        let memory = [
            ("fingerprint/it", &*format!("{:016x}", number.swap_bytes())),
            ("fingerprint/it.json", &serde_json::json!({ "deps": deps }).to_string()),
        ];
        write(&dir.path().join(unit), &[files, &memory].concat());
    }

    /// A workspace at `/src/shop` with a library and a program that uses it, as Cargo remembers them.
    fn workspace(library: impl AsRef<[u8]>, program: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let files = ["Cargo.toml", "lib/Cargo.toml", "lib/src/lib.rs", "src/main.rs", "target/.rustc_info.json"];
        write(dir.path(), &files.map(|name| (name, "")));
        let unit = |name: &str| format!("target/debug/build/{name}/{HASH}");
        add(&dir, &unit("lib"), 7, &[], &[("out/lib.d", &list("lib", "lib/src/lib.rs"))]);
        add(&dir, &unit("main"), 8, &[7], &[("out/main.d", &list("main", "src/main.rs")), ("out/main", program)]);
        fs::write(dir.path().join(unit("lib")).join("out/liblib.rlib"), library).unwrap();
        dir
    }

    /// Adds a build script and its run to the directory of a profile. Returns that of the run, in which there is a file
    /// `out/deep/a.txt`.
    fn add_run(dir: &tempfile::TempDir, profile: &str, text: &str) -> PathBuf {
        let [script, run] = ["1", "2"].map(|digit| format!("{profile}/build/lib/{}", digit.repeat(16)));
        add(dir, &script, 5, &[], &[("out/build.d", &list("lib", "lib/build.rs"))]);
        add(dir, &run, 6, &[5], &[("run/stdout", ""), ("out/deep/a.txt", text)]);
        dir.path().join(run)
    }

    /// What the compiler writes about its inputs.
    fn list(name: &str, inputs: &str) -> String {
        let lines: String = inputs.split(' ').map(|input| format!("{input}:\n")).collect();
        format!("/src/shop/target/debug/build/{name}/{HASH}/out/{name}.d: {inputs}\n\n{lines}")
    }

    fn remembered(dir: &tempfile::TempDir) -> [bool; 2] {
        ["lib", "main"]
            .map(|name| fsx::exists(&dir.path().join(format!("target/debug/build/{name}/{HASH}/fingerprint"))))
    }

    #[test]
    fn crates_that_a_program_with_the_old_path_uses_are_kept_without_it() {
        let dir = workspace("", "/src/shop/assets called");
        repair_copy(&dir);
        assert_eq!(remembered(&dir), [true, false]);
    }

    /// Whatever is linked to it looks for it where it says it is. Libraries of macros have a hash in their names, and are
    /// loaded by the compiler.
    #[test]
    fn a_dynamic_library_that_says_where_it_was_made_is_forgotten() {
        for (name, is_kept) in [("liblib.dylib".to_owned(), false), (format!("liblib-{HASH}.dylib"), true)] {
            let dir = workspace("", "");
            let library = format!("target/debug/build/lib/{HASH}/out/{name}");
            write(dir.path(), &[(&library, &format!("/src/shop/{library}\0"))]);
            repair_copy(&dir);
            assert_eq!(remembered(&dir), [is_kept, true], "{name}");
        }
    }

    /// No crate says that it uses the run, as if none could be compiled yet. In programs, the name of a generated source
    /// would not matter.
    #[test]
    fn what_a_build_script_has_written_is_only_kept_without_the_old_path() {
        let generated = "/src/shop/target/word.rs";
        for (text, is_kept) in [("/src/shop/lib/assets", false), (generated, false), ("nothing", true)] {
            let dir = workspace("", "");
            let inputs = list("lib", &format!("lib/src/lib.rs {generated}"));
            write(dir.path(), &[(&format!("target/debug/build/lib/{HASH}/out/lib.d"), &inputs)]);
            let run = add_run(&dir, "target/debug", text);
            repair_copy(&dir);
            let is_there = |name: &str| fsx::exists(&run.join(name));
            assert_eq!([is_there("fingerprint"), is_there("run/stdout"), is_there("out/deep/a.txt")], [is_kept; 3]);
            assert_eq!(remembered(&dir), [true, true]);
        }
    }

    /// Cargo gives units the same names if it does the same in two build directories. It builds what uses a forgotten one
    /// again, but only in the same directory.
    #[test]
    fn units_are_found_in_every_build_directory() {
        let dir = workspace("", "");
        write(dir.path(), &[("target/a/.rustc_info.json", ""), ("target/b/.rustc_info.json", "")]);
        let inputs = list("lib", "lib/src/lib.rs");
        let outdated = format!("{inputs}\n# env-dep:CARGO_MANIFEST_DIR=/src/shop\n");
        let found = [("a", outdated), ("b", inputs)].map(|(name, inputs)| {
            let profile = format!("target/{name}/debug");
            let [library, program] = ["lib", "main"].map(|name| format!("{profile}/build/{name}/{HASH}"));
            add(&dir, &library, 7, &[6], &[("out/lib.d", &inputs)]);
            let files = [("out/main.d", &*list("main", "src/main.rs")), ("out/main", "/src/shop/assets called")];
            add(&dir, &program, 8, &[7], &files);
            let run = add_run(&dir, &profile, "/src/shop/lib/assets");
            [dir.path().join(library).join("fingerprint"), dir.path().join(program).join("fingerprint"), run]
        });
        repair_copy(&dir);
        let is_there = |path: PathBuf| fsx::exists(&path);
        assert_eq!(found.map(|paths| paths.map(is_there)), [[false, true, false], [true, false, false]]);
    }

    #[test]
    fn a_protected_source_that_a_build_script_has_written_is_corrected() {
        let dir = workspace("", "");
        write(dir.path(), &[("target/debug/build/lib/2/out/place.rs", "\"/src/shop/lib\"")]);
        let file = dir.path().join("target/debug/build/lib/2/out/place.rs");
        let mut rights = fs::metadata(&file).unwrap().permissions();
        rights.set_readonly(true);
        fs::set_permissions(&file, rights).unwrap();
        repair_copy(&dir);
        assert_eq!(fs::read_to_string(&file).unwrap(), "\"/src/shop-1/lib\"");
    }

    #[test]
    #[cfg(unix)]
    fn links_that_a_build_script_has_made_lead_to_the_new_place() {
        let dir = workspace("", "");
        let run = add_run(&dir, "target/debug", "");
        write(dir.path(), &[("target/debug/deps/a", ""), ("target/debug/examples/a", "")]);
        let beside = ["target", "target/debug", "target/debug/deps", "target/debug/examples"];
        let links =
            [&[run.join("out/assets")], &beside.map(|place| dir.path().join(place).join("assets"))[..]].concat();
        for (old, new) in [("/src/shop/assets", "/src/shop-1/assets"), ("/usr/share", "/usr/share"), ("../a", "../a")] {
            links.iter().for_each(|link| std::os::unix::fs::symlink(old, link).unwrap());
            repair_copy(&dir);
            for link in &links {
                assert_eq!(fs::read_link(link).unwrap(), Path::new(new), "{}", link.display());
                fs::remove_file(link).unwrap();
            }
        }
    }

    /// In a copy, a relative one leads to another place in the copy.
    #[test]
    #[cfg(unix)]
    fn a_link_inside_of_a_build_directory_only_leads_out_of_a_copy_if_it_has_a_full_path() {
        let dir = workspace("", "");
        let target = dir.path().join("target");
        for (place, name) in [(Path::new("debug"), "last"), (&*target.join("debug"), "other")] {
            std::os::unix::fs::symlink(place, target.join(name)).unwrap();
        }
        assert_eq!(links(&target), [target.join("other")]);
    }

    #[test]
    fn programs_are_found_where_people_look_for_them() {
        let dir = tempfile::tempdir().unwrap();
        let example = format!("demo-{HASH}");
        let programs = |layout: &str, files: &[&str]| {
            let target = dir.path().join(layout);
            write(&target, &[(".rustc_info.json", ""), (&format!("debug/{layout}/x/a"), "")]);
            write(&target, &files.iter().map(|name| (*name, "")).collect::<Vec<_>>());
            let mut names: Vec<_> = programs(&target).iter().map(|path| file_name(path)).collect();
            names.sort();
            names
        };
        let own = ["debug/.cargo-lock", "debug/app", "debug/app.d", "debug/examples/demo", "debug/examples/demo.d"];
        assert_eq!(programs("build", &own), ["app", "demo"]);
        assert_eq!(programs("other", &own), ["app", "demo"], "Cargo puts the parts of programs elsewhere");
        assert_eq!(programs(".fingerprint", &own), ["app"], "Cargo has no other copy of the example");
        assert_eq!(programs(".fingerprint", &[&format!("debug/examples/{example}")]), ["app", "demo"]);
    }

    #[test]
    fn a_crate_is_forgotten_if_cargo_would_look_for_its_files_at_the_old_path() {
        let dir = workspace("", "");
        let record = format!("target/debug/build/lib/{HASH}/fingerprint/dep-lib-lib");
        write(dir.path(), &[(&record, "\x01\x1e\0\0\0/src/shop/lib/../shared/a.txt\0")]);
        repair_copy(&dir);
        assert_eq!(remembered(&dir), [false, true]);
    }

    /// Where Cargo builds the workspace `code/shop/api` outside of the checkout `code/shop`.
    fn places(files: &[(&str, &str)], variables: &[(&str, &str)]) -> Vec<(&'static str, String)> {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), files);
        let home = dir.path().join("home").to_string_lossy().into_owned();
        let variables: HashMap<&str, &str> = variables.iter().copied().chain([("CARGO_HOME", &*home)]).collect();
        let variable = |name: &str| variables.get(name).map(|value| (*value).to_owned());
        let top = dir.path().join("code").join("shop");
        let found = places_outside(&top, &top.join("api"), variable).into_iter();
        let inside = |place: PathBuf| place.strip_prefix(dir.path()).unwrap().to_string_lossy().replace('\\', "/");
        found.map(|(name, place)| (name, inside(place))).collect()
    }

    #[test]
    fn build_directories_outside_of_the_checkout_are_found() {
        let (near, far) = ("code/shop/.cargo/config.toml", "home/config.toml");
        let (own, shared) = ((near, "build.target-dir = 'own'"), (far, "build.target-dir = 'shared'"));
        let target = |place: &str| [("CARGO_TARGET_DIR", place.to_owned())];
        assert_eq!(places(&[], &[]), []);
        assert_eq!(places(&[shared], &[]), target("shared"));
        assert_eq!(places(&[shared, own], &[]), []);
        assert_eq!(places(&[shared], &[("CARGO_TARGET_DIR", "own")]), []);
        assert_eq!(places(&[own], &[("CARGO_BUILD_TARGET_DIR", "../../more")]), target("code/more"));
        // The old name of the file counts more.
        assert_eq!(places(&[shared, ("home/config", "build.target-dir = 'old'")], &[]), target("old"));
    }

    #[test]
    fn a_directory_for_parts_of_programs_is_found_if_it_is_the_same_for_all() {
        let each = "build.build-dir = '{cargo-cache-home}/{workspace-path-hash}'";
        assert_eq!(places(&[("code/.cargo/config.toml", each)], &[]), []);
        let shared = ("code/.cargo/config.toml", "build.build-dir = 'parts'");
        assert_eq!(places(&[shared], &[]), [("CARGO_BUILD_BUILD_DIR", "code/parts".to_owned())]);
        let own = "code/shop/api/.cargo/config.toml";
        for (place, found) in [
            ("{cargo-cache-home}/parts", Some("home/parts")),
            ("{workspace-root}/../../parts", Some("code/parts")),
            ("{workspace-root}/parts", None),
        ] {
            let found: Vec<_> = found.map(|found| ("CARGO_BUILD_BUILD_DIR", found.to_owned())).into_iter().collect();
            assert_eq!(places(&[(own, &format!("build.build-dir = '{place}'"))], &[]), found, "{place}");
        }
    }

    #[test]
    fn build_directories_inside_of_others_are_found() {
        for name in ["target", ".cache"] {
            let dir = tempfile::tempdir().unwrap();
            let outer = dir.path().join(name);
            let inner = ["cov/.rustc_info.json", "cov/debug/.fingerprint/x", "cov/wasm32-wasip1/debug/build/x"];
            write(&outer, &inner.map(|name| (name, "")));
            write(&outer, &[("of-others/build/out/a.json", "")]);
            assert!(is_target(&outer));
            let mut found = profiles(&outer);
            found.sort();
            assert_eq!(found, [outer.join("cov/debug"), outer.join("cov/wasm32-wasip1/debug")]);
        }
    }

    #[test]
    fn a_build_directory_is_known_by_its_tag_before_the_first_build_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let tag = |tool: &str| format!("Signature: 8a47\n# This file is a cache directory tag created by {tool}.\n");
        write(dir.path(), &[("own/CACHEDIR.TAG", &tag("cargo")), ("other/CACHEDIR.TAG", &tag("pytest"))]);
        assert_eq!(["own", "other"].map(|name| is_target(&dir.path().join(name))), [true, false]);
    }

    #[test]
    fn a_file_that_cargo_does_not_know_about_makes_its_package_outdated() {
        let dir = workspace("", "");
        forget_outdated(&dir.path().join("target"), dir.path(), &["lib/migrations/2.sql".into()]).unwrap();
        assert_eq!(remembered(&dir), [false, true]);
    }

    #[test]
    fn a_file_beside_one_that_a_crate_has_read_makes_the_crate_outdated() {
        let dir = workspace("", "");
        let inputs = list("main", "src/main.rs /src/shop/lib/migrations/1.sql");
        write(dir.path(), &[(&format!("target/debug/build/main/{HASH}/out/main.d"), &inputs)]);
        forget_outdated(&dir.path().join("target"), dir.path(), &["lib/assets/a.txt".into()]).unwrap();
        assert_eq!(remembered(&dir), [false, true]);
        forget_outdated(&dir.path().join("target"), dir.path(), &["lib/migrations/2.sql".into()]).unwrap();
        assert_eq!(remembered(&dir), [false, false]);
    }

    /// Every project has some that no program contains, and nearly always they are in these two places.
    #[test]
    fn a_text_for_people_only_matters_to_a_crate_that_has_read_something_beside_it() {
        for (read, path, is_kept) in [
            ("README.md", "HISTORY.md", true),
            ("README.md", "docs/2.md", true),
            ("docs/1.txt", "docs/2.md", false),
            ("README.md", "posts/2.md", false),
        ] {
            let dir = workspace("", "");
            let inputs = list("main", &format!("src/main.rs /src/shop/{read}"));
            write(dir.path(), &[(&format!("target/debug/build/main/{HASH}/out/main.d"), &inputs)]);
            forget_outdated(&dir.path().join("target"), dir.path(), &[path.into()]).unwrap();
            assert_eq!(remembered(&dir), [true, is_kept], "{path} beside {read}");
        }
    }

    #[test]
    fn every_other_file_makes_a_crate_outdated_whose_files_are_not_found() {
        let dir = workspace("", "");
        fs::rename(dir.path().join("lib"), dir.path().join("elsewhere")).unwrap();
        forget_outdated(&dir.path().join("target"), dir.path(), &["elsewhere/migrations/2.sql".into()]).unwrap();
        assert_eq!(remembered(&dir), [false, true]);
    }

    #[test]
    fn a_file_that_cargo_checks_itself_does_not_make_a_package_outdated() {
        let dir = workspace("", "");
        forget_outdated(&dir.path().join("target"), dir.path(), &["lib/src/lib.rs".into(), "README.md".into()])
            .unwrap();
        assert_eq!(remembered(&dir), [true, true]);
    }
}
