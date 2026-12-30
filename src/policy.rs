//! Decides what happens to files that git does not track.
//!
//! The question for each of them is who can tell whether it is right for another branch: the package
//! manager, the build tool that wrote it, or nobody.

use crate::db::sqlite;
use crate::fsx::{self, Kind};
use crate::{cargo, compose};
use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// How a file or directory that git ignores is treated when an environment changes hands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Installed by a package manager from a lockfile.
    Dependencies,
    /// Checked by the tool that wrote it before every use, so it may come from any branch.
    Cache,
    /// Built from the files of one branch and used without a check, so it is wrong for all others.
    Output,
    /// Everything else: settings, keys, data. Follows the main checkout.
    Settings,
}

/// Directories that build tools validate by content, time or key.
const CACHES: [&str; 35] = [
    ".angular",
    ".bloop",
    ".cache",
    ".ccls-cache",
    ".clangd",
    ".eslintcache",
    ".expo",
    ".gradle",
    ".hypothesis",
    ".kotlin",
    ".metals",
    ".mypy_cache",
    ".nox",
    ".nx",
    ".parcel-cache",
    ".pytest_cache",
    ".rollup.cache",
    ".rpt2_cache",
    ".ruff_cache",
    ".sass-cache",
    ".stack-work",
    ".stylelintcache",
    ".swc",
    ".terragrunt-cache",
    ".tox",
    ".turbo",
    ".vite",
    ".zig-cache",
    "DerivedData",
    "__pycache__",
    "_build",
    "dist-newstyle",
    "elm-stuff",
    "zig-cache",
    ".build",
];

/// Results of builds and tests.
const OUTPUTS: [&str; 20] = [
    ".coverage",
    ".next",
    ".nyc_output",
    ".open-next",
    ".output",
    ".serverless",
    "blob-report",
    "build",
    "cdk.out",
    "coverage",
    "dist",
    "htmlcov",
    "lcov.info",
    "out",
    "playwright-report",
    "public",
    "storybook-static",
    // Maven copies files there and never removes them. Other tools that use this name check what they have built.
    "target",
    "test-results",
    "zig-out",
];

/// The same, but only if a package [offers](is_offered) them. Elsewhere these names can mean anything: many applications have
/// their own code in `lib`, which the usual `.gitignore` for Python names.
const PACKAGE_OUTPUTS: [&str; 5] = ["cjs", "es", "esm", "lib", "umd"];

/// Kinds of files that compilers put next to the sources, where Make compares their times.
const OBJECTS: [&str; 8] = ["class", "cmi", "cmo", "cmx", "d", "hi", "lo", "o"];

/// Directories that are always the result of installing something.
const DEPENDENCIES: [&str; 4] = ["node_modules", "bower_components", "__pypackages__", ".terraform"];

fn has(dir: &Path, name: &str) -> bool {
    fsx::exists(&dir.join(name))
}

fn is_dir(path: &Path) -> bool {
    fsx::meta(path).is_ok_and(|meta| meta.kind == Kind::Dir)
}

/// Whether the extension of a path is one of these.
pub fn is_one_of(path: &Path, extensions: &[&str]) -> bool {
    path.extension().is_some_and(|found| extensions.iter().any(|known| found == *known))
}

fn has_extension(dir: &Path, extensions: &[&str]) -> bool {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.file_name()).any(|name| is_one_of(Path::new(&name), extensions))
}

/// Whether a build tool has marked a directory as its own.
fn has_build_record(dir: &Path) -> bool {
    // direnv does that as well, but people let servers for tests keep their data there.
    !dir.ends_with(".direnv") && ["CACHEDIR.TAG", "CMakeCache.txt", "build.ninja"].iter().any(|name| has(dir, name))
}

/// Whether a directory is a Python virtual environment.
pub fn is_venv(dir: &Path) -> bool {
    has(dir, "pyvenv.cfg")
}

/// More caches, which the settings of the project name. A process works for one project only.
static NAMED: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// Adds caches to those that we know. Each path is the name of one, or the end of its path. A database comes with its log.
pub fn add_caches(paths: &[PathBuf]) {
    let _ = NAMED.set(paths.iter().flat_map(|path| sqlite::files_of(path)).collect());
}

/// Whether a path or something above it is one of these caches.
fn is_named_cache(path: &Path) -> bool {
    let Some(names) = NAMED.get().filter(|names| !names.is_empty()) else {
        return false;
    };
    let is_named = |dir: &Path| names.iter().any(|name| dir.ends_with(name));
    // Git names the files in a directory one by one if it tracks others there. Above the checkout, the names mean nothing.
    is_named(path) || path.ancestors().skip(1).take_while(|dir| !has(dir, ".git")).any(is_named)
}

/// Classifies an ignored path. `path` is absolute.
pub fn class_of(path: &Path) -> Class {
    match known_class_of(path) {
        Class::Output | Class::Settings if is_named_cache(path) => Class::Cache,
        class => class,
    }
}

/// Whether checkouts can use something together. Of packages, each branch may need others.
pub fn can_be_shared(path: &Path) -> bool {
    class_of(path) != Class::Dependencies
}

/// Whether a package manager installs something at a path, as far as the name and what is next to it tell.
fn is_installed(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let parent = path.parent().unwrap_or(path);
    match name {
        ".pnp.cjs" | ".pnp.loader.mjs" | ".pnp.data.json" => true,
        "vendor" => has(parent, "composer.json"),
        "bundle" => parent.ends_with("vendor"),
        "deps" => has(parent, "mix.exs"),
        "Pods" => has(parent, "Podfile"),
        ".dart_tool" => has(parent, "pubspec.yaml"),
        "cache" | "unplugged" | "install-state.gz" => parent.ends_with(".yarn"),
        "envs" => parent.ends_with(".pixi"),
        _ => DEPENDENCIES.contains(&name),
    }
}

/// The directory of installed packages in which a path is that of a package or of a file next to them. What is in a package
/// has none: if git names that alone, it has other files of the package, so this one may be somebody's work.
pub fn packages_around(path: &Path) -> Option<&Path> {
    let above = path.parent()?;
    let is_owner = above.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"@"));
    let of_owner = above.parent().filter(|dir| is_owner || dir.ends_with("vendor"));
    let found = [Some(above), of_owner].into_iter().flatten().find(|dir| is_installed(dir))?;
    // What is in a repository belongs to that, no matter where it is.
    let is_repository = |dir| has(dir, ".git");
    (!is_installed(path) && !is_repository(above) && !is_repository(found)).then_some(found)
}

/// Ignored paths of a checkout, but directories of installed packages as a whole. Git names what is in one of them if it has
/// a file there itself.
pub fn with_whole_packages<'a>(top: &Path, ignored: impl IntoIterator<Item = &'a PathBuf>) -> BTreeSet<PathBuf> {
    let whole = |path: &PathBuf| {
        let place = top.join(path);
        let packages = packages_around(&place).and_then(|dir| dir.strip_prefix(top).ok());
        packages.unwrap_or(path).to_path_buf()
    };
    ignored.into_iter().map(whole).collect()
}

fn known_class_of(path: &Path) -> Class {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let parent = path.parent().unwrap_or(path);
    let beside = |file: &str| has(parent, file);
    let in_directory = |expected: &str| parent.file_name() == Some(OsStr::new(expected));

    // Few directories are ignored, but there may be thousands of files.
    let is_file = fsx::meta(path).is_ok_and(|meta| meta.kind == Kind::File);
    if is_installed(path) || (!is_file && is_venv(path)) {
        return Class::Dependencies;
    }
    let cached = match name {
        // Next.js keeps its compiler cache here; the rest of its directory is output.
        "cache" => in_directory(".next") || in_directory("dev"),
        // Gradle, Ninja and .NET record what went into each output. Many others use the same names.
        "build" => {
            let known = ["build.gradle", "build.gradle.kts", "meson.build", "settings.gradle", "settings.gradle.kts"];
            known.iter().any(|file| beside(file))
        }
        "bin" | "obj" => has_extension(parent, &["csproj", "fsproj", "vbproj"]),
        "target" => !beside("pom.xml"),
        // Everything but the settings is Pixi's own.
        _ if in_directory(".pixi") => name != "config.toml",
        _ => CACHES.contains(&name) || (is_file && is_object(path)),
    };
    if cached || (!is_file && has_build_record(path)) {
        return Class::Cache;
    }
    if is_build_record(path) {
        return if only_checks_types(path) { Class::Cache } else { Class::Output };
    }
    if OUTPUTS.contains(&name) || (PACKAGE_OUTPUTS.contains(&name) && (is_offered(path) || beside("rescript.json"))) {
        return Class::Output;
    }
    // Written by a build into the directory with the settings of a tool.
    if name == "output" && (in_directory(".svelte-kit") || in_directory(".vercel")) {
        return Class::Output;
    }
    Class::Settings
}

/// Whether the `package.json` beside a directory says that others get what is in it.
fn is_offered(dir: &Path) -> bool {
    let text = std::fs::read(dir.with_file_name("package.json")).unwrap_or_default();
    let manifest: Value = serde_json::from_slice(&text).unwrap_or_default();
    let parts = ["exports", "files", "main", "module", "types"].map(|part| manifest[part].to_string());
    let mut paths = parts.iter().flat_map(|part| part.split('"')).map(|word| word.trim_start_matches(['.', '/']));
    paths.any(|path| path.split('/').next().map(OsStr::new) == dir.file_name())
}

/// Whether a build result is only for people to read.
pub fn is_report(path: &Path) -> bool {
    const REPORTS: [&str; 8] = [
        ".coverage",
        ".nyc_output",
        "blob-report",
        "coverage",
        "htmlcov",
        "lcov.info",
        "playwright-report",
        "test-results",
    ];
    path.file_name().is_some_and(|name| REPORTS.iter().any(|known| name == *known))
}

/// Whether Make and the like keep a file up to date with the times of the sources.
pub fn is_object(path: &Path) -> bool {
    is_one_of(path, &OBJECTS)
}

/// Whether programs or scripts load a file that a compiler has made, here or elsewhere.
pub fn is_module(path: &Path) -> bool {
    is_one_of(path, &["bundle", "dll", "dylib", "node", "pyd", "so"])
}

/// Whether TypeScript or Task has written down here what it has built. Without the results this does harm: the tool
/// believes that they are there.
pub fn is_build_record(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().contains("tsbuildinfo"))
        || path.ends_with(".task/checksum")
        || path.ends_with(".task/timestamp")
}

/// Records of TypeScript in a directory that is copied for other reasons, where some projects keep them.
pub fn records_inside(path: &Path) -> Vec<PathBuf> {
    let dirs = match path.file_name().and_then(OsStr::to_str) {
        Some("node_modules") => vec![path.join(".tmp")],
        Some(".cache") => [vec![path.to_path_buf()], fsx::children(path)].concat(),
        // Not deeper, because there can be thousands of files.
        _ if is_dir(path) && class_of(path) == Class::Settings => vec![path.to_path_buf()],
        _ => return Vec::new(),
    };
    dirs.iter().flat_map(|dir| fsx::children(dir)).filter(|path| is_build_record(path)).collect()
}

/// Whether the project of a record only checks types, so that there are no compiled files.
fn only_checks_types(record: &Path) -> bool {
    let name = Path::new(record.file_name().unwrap_or_default()).with_extension("json");
    // The record can be in a directory for tools, such as `node_modules/.tmp`.
    let mut dirs = record.ancestors().skip(1).take(3);
    dirs.find_map(|dir| std::fs::read_to_string(dir.join(&name)).ok()).is_some_and(|settings| {
        settings.lines().filter_map(|line| line.split_once("\"noEmit\"")).any(|(before, value)| {
            let is_comment = before.contains("//") || before.contains("/*");
            !is_comment && value.trim_start_matches([' ', ':']).starts_with("true")
        })
    })
}

/// The parts of a directory that are caches, without those that are links. None if it is a link itself.
pub fn caches_inside(dir: &Path) -> Vec<PathBuf> {
    let known: &[&str] = if dir.ends_with(".next") { &["cache", "dev/cache"] } else { &[] };
    // Of a name such as `data/models`, the directory may be the first part.
    let parts = |name: &'static PathBuf| name.ancestors().skip(1).map(move |above| (above, name.strip_prefix(above)));
    let named = NAMED.get().into_iter().flatten().flat_map(parts).filter(|(above, _)| dir.ends_with(above));
    let is_there = |inside: &&Path| {
        fsx::is_within(dir, inside) && fsx::meta(&dir.join(inside)).is_ok_and(|meta| meta.kind != Kind::Link)
    };
    let found = known.iter().map(Path::new).chain(named.filter_map(|(_, inside)| inside.ok())).filter(is_there);
    found.map(|inside| dir.join(inside)).collect()
}

/// Build results inside a directory that holds other things as well. None if it is a link.
pub fn outputs_inside(path: &Path) -> Vec<PathBuf> {
    let known: &[&str] = match path.file_name().and_then(OsStr::to_str) {
        Some(".svelte-kit" | ".vercel") => &["output"],
        _ => &[],
    };
    let is_there = |inside: &&&str| fsx::is_within(path, Path::new(inside)) && fsx::exists(&path.join(inside));
    known.iter().filter(is_there).map(|inside| path.join(inside)).collect()
}

/// Whether the tool that uses a cache looks for sources that are newer than what it has built. Then the
/// cache is only right together with the times of the files that it was made from. Most tools with a hidden
/// directory compare contents instead.
pub fn compares_times(cache: &Path) -> bool {
    let name = cache.file_name().and_then(OsStr::to_str).unwrap_or_default();
    is_object(cache)
        || is_build_record(cache)
        || [".ccls-cache", ".stack-work"].contains(&name)
        || cargo::is_target(cache)
        || (!name.starts_with('.')
            && !matches!(name, "__pycache__" | "zig-cache" | "cache")
            // What Pixi has written down about its tasks, and what it has installed. In others, it builds packages.
            && !matches!(name, "activation-env-v0" | "solve-group-envs" | "task-cache-v0")
            // About the tool that uses this one, we know nothing.
            && !(is_named_cache(cache) && known_class_of(cache) != Class::Cache))
}

/// Whether a file is the source text of a program.
pub fn is_source(path: &Path) -> bool {
    const KNOWN: [&str; 35] = [
        "c", "cc", "cjs", "cpp", "cs", "cts", "cxx", "dart", "ex", "go", "h", "hpp", "hs", "java", "js", "jsx", "kt",
        "lua", "m", "mjs", "mm", "mts", "php", "py", "pyi", "pyx", "rb", "rs", "scala", "svelte", "swift", "ts", "tsx",
        "vue", "zig",
    ];
    is_one_of(path, &KNOWN)
}

/// Whether something is surely code that a program has written. Everything else can be somebody's work or data.
pub fn is_generated_code(path: &Path) -> bool {
    let is_part = |file: &Path| {
        is_source(file)
            || is_module(file)
            || is_one_of(file, &["graphql", "map", "prisma", "wasm"])
            || file.ends_with("package.json")
            || can_be_made_again(file, true)
    };
    if is_dir(path) {
        return is_generated(path) && !holds(path, |file| !is_part(file));
    }
    // People call the programs themselves `data_gen.py` or `codegen.ts`.
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let (stem, rest) = name.split_once('.').unwrap_or((name, ""));
    let is_named = rest.split('.').any(|part| ["freezed", "gen", "generated", "pb"].contains(&part))
        || ["_generated", "_pb2", "_pb2_grpc"].iter().any(|end| stem.ends_with(end));
    is_named && is_part(path)
}

/// Whether something is named like code that a program has written, which is often ignored. Scripts and data can have such a
/// name as well, and so can a directory with nothing but data.
pub fn is_generated(path: &Path) -> bool {
    const WORDS: [&str; 10] =
        ["__generated__", "_generated", "autogen", "codegen", "freezed", "gen", "generated", "pb", "pb2", "pb2_grpc"];
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let is_named = WORDS.contains(&name) || name.split('.').skip(1).any(|part| WORDS.contains(&part)) || {
        let stem = name.split('.').next().unwrap_or(name);
        WORDS.iter().any(|word| stem.strip_suffix(word).is_some_and(|rest| rest.ends_with(['_', '-'])))
    };
    is_named && (!is_dir(path) || holds(path, is_source))
}

/// Whether there is such a file anywhere in a directory.
fn holds(dir: &Path, is_wanted: impl Fn(&Path) -> bool + Sync) -> bool {
    let is_found = AtomicBool::new(false);
    fsx::walk(dir, |path, item| {
        if item.meta.kind != Kind::Dir && is_wanted(path) {
            is_found.store(true, Ordering::Relaxed);
        }
        !is_found.load(Ordering::Relaxed)
    });
    is_found.into_inner()
}

/// Files that nobody would miss, besides those of the other classes. `.netlify` and `.wrangler` hold databases for tests.
const REPLACEABLE: [&str; 14] = [
    ".DS_Store",
    ".astro",
    ".docusaurus",
    ".fetch",
    ".idea",
    ".nuxt",
    ".react-router",
    ".svelte-kit",
    ".tanstack",
    ".vs",
    "Thumbs.db",
    "next-env.d.ts",
    "nul",
    "xcuserdata",
];

/// Names of build results that mean something else where nothing is built, as in `storage/public`.
const COMMON_NAMES: [&str; 6] = ["build", "coverage", "dist", "out", "public", "target"];

/// Whether what git ignores in a directory belongs to a tool even if there are files of the project as well.
pub fn is_of_tool(dir: &Path) -> bool {
    let name = dir.file_name().and_then(OsStr::to_str).unwrap_or_default();
    match class_of(dir) {
        Class::Dependencies => true,
        Class::Cache => !COMMON_NAMES.contains(&name),
        Class::Output | Class::Settings => false,
    }
}

/// Files by which tools know the top of a project.
const MANIFESTS: [&str; 32] = [
    "BUILD.bazel",
    "CMakeLists.txt",
    "Cargo.toml",
    "GNUmakefile",
    "Gemfile",
    "Justfile",
    "Makefile",
    "Package.swift",
    "Taskfile.yml",
    "WORKSPACE",
    "build.gradle",
    "build.gradle.kts",
    "build.sbt",
    "build.zig",
    "composer.json",
    "deno.json",
    "deno.jsonc",
    "deps.edn",
    "dune-project",
    "foundry.toml",
    "go.mod",
    "hugo.toml",
    "justfile",
    "meson.build",
    "mix.exs",
    "mkdocs.yml",
    "package.json",
    "pom.xml",
    "project.clj",
    "pubspec.yaml",
    "settings.gradle",
    "settings.gradle.kts",
];
/// The same for tools of Python.
const PYTHON_MANIFESTS: [&str; 3] = ["conf.py", "pyproject.toml", "setup.py"];

/// Whether a directory is the top of a checkout, or of a project in it.
pub fn is_project(dir: &Path) -> bool {
    has(dir, ".git") || MANIFESTS.iter().chain(&PYTHON_MANIFESTS).any(|name| has(dir, name))
}

/// Whether tools build something with one of the common names in a directory. People choose such names, too: scripts in
/// Python often write the results of experiments to `out`.
fn is_built_in(dir: &Path, name: &str) -> bool {
    let of_python: &[&str] = if ["build", "coverage", "dist"].contains(&name) { &PYTHON_MANIFESTS } else { &[] };
    // Many programs have settings of the same name as those of Zola.
    let is_of_zola = name == "public" && has(dir, "config.toml");
    is_of_zola || MANIFESTS.iter().chain(of_python).any(|name| has(dir, name)) || has_extension(dir, &["cabal"])
}

/// Whether an ignored path holds nothing that somebody would miss. If it `is_inside` a directory that git ignores as a
/// whole, less is known about it: that directory may hold the results of somebody's experiments.
pub fn can_be_made_again(path: &Path, is_inside: bool) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let parent = path.parent().unwrap_or(path);
    let is_leftover =
        |extension: &OsStr| extension == "pyc" || extension == "egg-info" || (extension == "log" && !is_inside);
    if parent.file_name() == Some(OsStr::new(".idea")) {
        // Changes that somebody has put away for later. The rest are settings of the editor.
        return name != "shelf";
    }
    // Some packages offer the very files that somebody has written. What a compiler makes has its sources elsewhere.
    let is_written = PACKAGE_OUTPUTS.contains(&name) && !has(parent, "src");
    if (is_written || COMMON_NAMES.contains(&name) && !is_built_in(parent, name)) && !has_build_record(path) {
        return false;
    }
    // Laravel keeps compiled templates and its cache there.
    let is_of_framework = path.ancestors().skip(1).any(|dir| dir.ends_with("storage/framework"));
    // Compilers list the sources of an object in a file next to it. Scripts for DTrace have the same extension.
    let is_script = is_one_of(path, &["d"]) && !fsx::exists(&path.with_extension("o"));
    // A program has looked for a database.
    let is_empty_database = || path.file_name().is_some_and(sqlite::has_usual_name) && sqlite::is_vacant(path);
    is_of_framework
        || is_draft(path)
        || is_empty_database()
        || (is_about_running_program(path) && !path.is_dir())
        || compose::is_ours(path)
        || REPLACEABLE.contains(&name)
        || path.extension().is_some_and(is_leftover)
        || (class_of(path) != Class::Settings && !is_script)
        || (!is_inside && is_generated_code(path))
}

/// Whether something is, or is in, a copy that we have not completed.
pub fn is_draft(path: &Path) -> bool {
    path.iter().any(|name| name.to_string_lossy().starts_with(fsx::PART))
}

/// The directories with clones of repositories among installed packages. People work in those, too.
pub fn places_of_clones(installed: &Path) -> Vec<PathBuf> {
    let places = match installed.file_name().and_then(OsStr::to_str) {
        // Mix
        Some("deps") => vec![installed.to_owned()],
        // Composer has a directory for each author.
        Some("vendor") => fsx::children(installed),
        _ if is_venv(installed) => vec![installed.join("src")],
        _ => Vec::new(),
    };
    places.into_iter().filter(|path| is_dir(path)).collect()
}

/// Whether programs keep files in a directory that nobody would miss. Somebody's own can be among them: people and agents
/// put notes there, and editors changes that are meant for later.
pub fn is_scratch(dir: &Path) -> bool {
    let name = dir.file_name().and_then(OsStr::to_str).unwrap_or_default();
    name == ".idea" || ["log", "logs", "temp", "tmp"].contains(&name) && dir.parent().is_some_and(is_project)
}

/// Whether something in such a directory is named like what programs put there.
pub fn is_temporary(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let is_known = |extension: &OsStr| ["cache", "lock", "log", "tmp"].iter().any(|known| extension == *known);
    ["cache", "pids", "sessions", "sockets"].contains(&name)
        || path.extension().is_some_and(is_known)
        || can_be_made_again(path, true)
}

/// Whether a file says that a program is running, and how to reach it. Whoever found a copy in another checkout would ask
/// or stop the wrong program.
fn is_about_running_program(path: &Path) -> bool {
    let is_in = |dir: &str| path.parent().is_some_and(|parent| parent.ends_with(dir));
    match path.file_name().and_then(OsStr::to_str).unwrap_or_default() {
        "lock" => is_in(".next/dev"),
        "dev.json" => is_in(".astro"),
        // Nx
        "server-process.json" => is_in("d"),
        // Nuxt, the daemon of mypy, REPLs of Clojure, and Laravel Octane
        "nuxt.lock" | ".dmypy.json" | ".nrepl-port" | "octane-server-state.json" => true,
        // Nitro. The file of the same name in `.output` tells how to start what was built.
        "nitro.json" => is_in(".nuxt") || is_in(".nitro"),
        // sbt
        "active.json" => is_in("target"),
        // As long as it exists, pages of Laravel load their scripts from the address in it.
        "hot" => is_in("public"),
        _ => is_one_of(path, &["pid", "port", "sock"]),
    }
}

/// Whether something must not get to another branch, wherever that has its checkout: it says that a program
/// is running, or it holds results without a record of what they were made from.
pub fn belongs_to_branch(path: &Path, kind: Kind) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let parent = path.parent().unwrap_or(path);
    let grandparent = parent.parent().unwrap_or(parent);
    let named = |dir: &Path, expected: &str| dir.file_name() == Some(OsStr::new(expected));
    match kind {
        Kind::Other => true,
        Kind::Link => false,
        Kind::File => is_about_running_program(path),
        Kind::Dir => match name {
            // The names of virtual machines that are there only once. direnv keeps packages and settings for the shell that
            // fit one branch, and makes them again where they are missing.
            ".direnv" | ".vagrant" => true,
            // Vite looks at the lockfile, but not at packages of the project itself. Nitro says there which server runs.
            ".vite" | ".nitro" => named(parent, "node_modules"),
            // Next.js stores the answers of servers here. Webpack takes packages for unchanged as long as their
            // version is the same.
            "fetch-cache" | "webpack" => {
                named(parent, "cache") && (named(grandparent, ".next") || named(grandparent, "dev"))
            }
            _ => false,
        },
    }
}

/// Whether something in the main checkout must not appear in a checkout with another path: it belongs to
/// its branch, or it holds absolute paths that we cannot rewrite.
pub fn breaks_when_moved(path: &Path, kind: Kind) -> bool {
    if belongs_to_branch(path, kind) {
        return true;
    }
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let parent = path.parent().unwrap_or(path);
    let grandparent = parent.parent().unwrap_or(parent);
    let named = |dir: &Path, expected: &str| dir.file_name() == Some(OsStr::new(expected));
    match kind {
        Kind::Other => true,
        Kind::Link => name.starts_with("bazel-"),
        Kind::File => {
            let laravel = named(parent, "cache") && named(grandparent, "bootstrap") && name.ends_with(".php");
            // Older versions of pytest show the path of the main checkout when a test fails.
            let pytest = name.ends_with(".pyc") && name.contains("-pytest-");
            // Yarn starts programs by the paths in here. They are absolute if it installs like pnpm.
            let yarn = name == "install-state.gz" && has(grandparent, "node_modules/.store");
            // CMake leaves its file in the source directory itself if somebody has built there.
            laravel || pytest || yarn || name == "CMakeCache.txt"
        }
        Kind::Dir => match name {
            ".cache" => named(parent, "node_modules"),
            ".build" => has(parent, "Package.swift"),
            // Gradle would build the native modules of the main checkout, and into its directories.
            "autolinking" => named(parent, "generated"),
            // Bloop would compile the sources of the main checkout, and into its directories.
            ".bloop" | ".devenv" | ".vs" | "CMakeFiles" | "DerivedData" => true,
            "configuration-cache" => named(parent, ".gradle"),
            // What was built can only be brought up to date with the lists in `obj`, which contain paths.
            "bin" | "obj" => has_extension(parent, &["csproj", "fsproj", "vbproj"]),
            "cache" => {
                (named(parent, "var") && has(grandparent, "symfony.lock"))
                    || (named(parent, "dev") && named(grandparent, ".next"))
            }
            // The development server of Next.js starts from the beginning at another path.
            "dev" => named(parent, ".next"),
            // Pixi refuses an environment that was moved.
            _ if named(parent, ".pixi") => true,
            // On Windows, each launcher of a Python environment is a program with the path in it.
            _ => has(path, "CMakeCache.txt") || has(path, "meson-info") || (cfg!(windows) && is_venv(path)),
        },
    }
}

/// Whether other projects of the machine have the same files as some installed packages, and not copies of them.
///
/// pnpm, Bun and uv keep each file once and give it a name in every project. But if a package is a directory of the
/// project itself, pnpm and Bun do the same with the files that are there.
pub fn shares_files(installed: &Path) -> bool {
    let has = |record: PathBuf, text: &str| Some(std::fs::read_to_string(record).ok()?.contains(text));
    has(installed.join("pyvenv.cfg"), "\nuv = ")
        .or_else(|| has(installed.join(".pnpm/lock.yaml"), "type: directory").map(|has_own| !has_own))
        .or_else(|| has(installed.with_file_name("bun.lock"), "@file:").map(|has_own| !has_own))
        .unwrap_or(false)
}

/// Whether an entry of a directory that breaks as a whole can be kept after all.
pub fn survives_move(path: &Path) -> bool {
    // Turborepo names entries by the hash of their inputs.
    path.ends_with("node_modules/.cache/turbo")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    fn class_in(files: &[&str], path: &str) -> Class {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &files.iter().map(|file| (*file, "")).collect::<Vec<_>>());
        class_of(&dir.path().join(path))
    }

    #[test]
    fn a_virtual_environment_is_recognised_by_its_configuration() {
        assert_eq!(class_in(&["env39/pyvenv.cfg"], "env39"), Class::Dependencies);
    }

    #[test]
    fn pixi_has_its_settings_beside_its_environments() {
        let paths = [
            (".pixi", Class::Settings),
            (".pixi/envs", Class::Dependencies),
            (".pixi/config.toml", Class::Settings),
            (".pixi/task-cache-v0", Class::Cache),
        ];
        for (path, class) in paths {
            assert_eq!(class_in(&[".pixi/config.toml", ".pixi/envs/default/a"], path), class, "{path}");
        }
    }

    #[test]
    fn packages_are_shared_unless_they_are_directories_of_the_project() {
        let directory = "resolution: {directory: ui, type: directory}";
        for (installed, record, text, expected) in [
            ("node_modules", "node_modules/.pnpm/lock.yaml", "resolution: {integrity: sha512-1}", true),
            ("node_modules", "node_modules/.pnpm/lock.yaml", directory, false),
            ("node_modules", "bun.lock", r#""a": ["a@1.0.0", "", {}, "sha512-1"]"#, true),
            ("node_modules", "bun.lock", r#""ui": ["ui@file:ui", {}]"#, false),
            ("node_modules", "node_modules/.yarn-state.yml", "nmMode: hardlinks-local", false),
            (".venv", ".venv/pyvenv.cfg", "home = /usr/bin\nuv = 0.9.18\n", true),
            (".venv", ".venv/pyvenv.cfg", "home = /usr/bin\n", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[(record, text)]);
            assert_eq!(shares_files(&dir.path().join(installed)), expected, "{record}: {text}");
        }
    }

    #[test]
    fn vendor_is_only_a_dependency_directory_of_composer() {
        assert_eq!(class_in(&["composer.json", "vendor/a"], "vendor"), Class::Dependencies);
        assert_eq!(class_in(&["vendor/a"], "vendor"), Class::Settings);
    }

    #[test]
    fn packages_that_git_names_one_by_one_belong_together() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("web/composer.json", ""), ("mix.exs", ""), ("Podfile", ""), ("Pods/.git", "")]);
        for (path, expected) in [
            ("web/node_modules/a", Some("web/node_modules")),
            ("node_modules/.package-lock.json", Some("node_modules")),
            ("node_modules/@a/b", Some("node_modules")),
            ("web/vendor/a/b", Some("web/vendor")),
            ("deps/a", Some("deps")),
            ("vendor/a", None),
            ("vendor/bundle", None),
            // Somebody may have written these. The last one is in another repository.
            ("node_modules/a/new.js", None),
            ("web/vendor/a/b/new.php", None),
            ("Pods/a", None),
        ] {
            let found = packages_around(&dir.path().join(path)).map(Path::to_path_buf);
            assert_eq!(found, expected.map(|expected| dir.path().join(expected)), "{path}");
        }
    }

    #[test]
    fn a_tagged_directory_is_a_cache() {
        assert_eq!(class_in(&["out/CACHEDIR.TAG"], "out"), Class::Cache);
    }

    #[test]
    fn the_cache_of_next_is_kept_but_its_output_is_not() {
        assert_eq!(class_in(&[".next/cache/x"], ".next/cache"), Class::Cache);
        assert_eq!(class_in(&[".next/server/x"], ".next"), Class::Output);
    }

    #[test]
    fn a_cache_behind_a_link_belongs_to_somebody_else() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[("one/.next/cache/x", ""), ("one/.next/dev/cache/x", ""), ("two/.next/x", ""), ("three/x", "")],
        );
        let [one, two, three] = ["one/.next", "two/.next", "three/.next"].map(|path| dir.path().join(path));
        fsx::make_dir_link(&one.join("dev"), &two.join("dev")).unwrap();
        fsx::make_dir_link(&one.join("cache"), &two.join("cache")).unwrap();
        fsx::make_dir_link(&one, &three).unwrap();
        assert_eq!(caches_inside(&one), [one.join("cache"), one.join("dev/cache")]);
        assert_eq!([caches_inside(&two), caches_inside(&three)], [Vec::<PathBuf>::new(), Vec::new()]);
    }

    #[test]
    fn build_is_a_cache_only_for_gradle() {
        // Where only its settings are, it writes nothing but reports.
        for file in ["build.gradle.kts", "settings.gradle.kts"] {
            assert_eq!(class_in(&[file, "build/x"], "build"), Class::Cache, "{file}");
        }
        assert_eq!(class_in(&["build/x"], "build"), Class::Output);
    }

    #[test]
    fn unknown_files_follow_the_main_checkout() {
        assert_eq!(class_in(&[".env"], ".env"), Class::Settings);
    }

    #[test]
    fn lib_is_an_output_only_if_a_package_offers_it() {
        for (manifest, expected) in [
            (r#"{"main": "./lib/index.js"}"#, Class::Output),
            (r#"{"exports": {".": {"import": "./dist/a.js", "require": "./lib/a.cjs"}}}"#, Class::Output),
            (r#"{"files": ["/lib/**/*.js"]}"#, Class::Output),
            (r#"{"name": "lib", "main": "index.js", "scripts": {"lint": "eslint lib"}}"#, Class::Settings),
            (r#"{"main": "library/lib/index.js"}"#, Class::Settings),
            ("", Class::Settings),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("package.json", manifest), ("lib/a.js", "")]);
            assert_eq!(class_of(&dir.path().join("lib")), expected, "{manifest}");
        }
        assert_eq!(class_in(&["rescript.json", "lib/bs/a.cmj"], "lib"), Class::Output);
        assert_eq!(class_in(&["lib/a"], "lib"), Class::Settings);
    }

    #[test]
    fn what_a_package_offers_is_replaceable_only_if_its_sources_are_elsewhere() {
        for (source, expected) in [("src/a.ts", true), ("index.ts", false)] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &[("package.json", r#"{"main": "lib/a.js"}"#), ("lib/a.js", ""), (source, "")]);
            assert_eq!(can_be_made_again(&dir.path().join("lib"), false), expected, "{source}");
        }
    }

    #[test]
    fn target_is_a_cache_unless_maven_has_made_it() {
        assert_eq!(class_in(&["Cargo.toml", "target/a"], "target"), Class::Cache);
        assert_eq!(class_in(&["pom.xml", "target/classes/a"], "target"), Class::Output);
        assert_eq!(class_in(&["pom.xml", "target/CACHEDIR.TAG"], "target"), Class::Cache);
    }

    #[test]
    fn objects_among_the_sources_are_a_cache() {
        for path in ["src/a.o", "src/Shop.class"] {
            assert_eq!(class_in(&[path], path), Class::Cache, "{path}");
        }
        // By convention, a directory of this name holds settings.
        assert_eq!(class_in(&["conf.d/a"], "conf.d"), Class::Settings);
    }

    #[test]
    fn a_record_of_compiled_files_is_an_output_like_them() {
        for name in ["tsconfig.tsbuildinfo", ".tsbuildinfo", ".task/checksum"] {
            assert_eq!(class_in(&["tsconfig.json", name], name), Class::Output, "{name}");
        }
    }

    #[test]
    fn a_record_of_checked_types_is_a_cache() {
        let class_with = |settings: &str| {
            let dir = tempfile::tempdir().unwrap();
            write(
                dir.path(),
                &[("app.json", settings), ("app.tsbuildinfo", ""), ("node_modules/.tmp/app.tsbuildinfo", "")],
            );
            let inside = records_inside(&dir.path().join("node_modules"));
            [&dir.path().join("app.tsbuildinfo"), &inside[0]].map(|record| class_of(record))
        };
        assert_eq!(class_with("{ \"compilerOptions\": { \"noEmit\": true } }"), [Class::Cache; 2]);
        // As TypeScript itself writes it into new projects.
        assert_eq!(class_with("{\n  // \"noEmit\": true, /* Do not emit outputs. */\n}"), [Class::Output; 2]);
    }

    /// This counts for the whole process, so no other test may use these names.
    #[test]
    fn settings_can_name_more_caches() {
        add_caches(&["weights".into(), "out/fetched".into()]);
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("weights");
        let files = ["a/weights/x", "out/fetched/x", "out/app.js", "fetched/x", "weights-of-mine"];
        write(&top, &[&[(".git", "")][..], &files.map(|path| (path, ""))].concat());
        assert_eq!(
            files.map(|path| class_of(&top.join(path))),
            [Class::Cache, Class::Cache, Class::Settings, Class::Settings, Class::Settings]
        );
        assert_eq!([class_of(&top.join("out/fetched")), class_of(&top.join("out"))], [Class::Cache, Class::Output]);
        assert_eq!(caches_inside(&top.join("out")), [top.join("out/fetched")]);
        assert_eq!(caches_inside(&top.join("a")), [top.join("a/weights")]);
        assert!(!compares_times(&top.join("a/weights")));
    }

    #[test]
    fn some_caches_are_right_only_next_to_sources_of_the_same_times() {
        let compares = |path: &str| compares_times(Path::new(path));
        assert!(
            ["target", "price.o", ".stack-work", ".cache/tsbuildinfo.json", ".pixi/build"].into_iter().all(compares)
        );
        assert!(![".gradle", "__pycache__", ".next/cache"].into_iter().any(compares));
        assert!(!["activation-env-v0", "solve-group-envs", "task-cache-v0"].into_iter().any(compares));
    }

    #[test]
    fn generated_code_is_recognised_by_its_name_and_by_sources() {
        for name in ["api/user.pb.go", "api/user_pb2.py", "graphql.gen.ts", "schema.generated.json"] {
            assert!(is_generated(Path::new(name)), "{name}");
        }
        for name in ["src/general.ts", "agenda.py", "local_settings.py", "gen-notes.md"] {
            assert!(!is_generated(Path::new(name)), "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("src/__generated__/api/user.ts", ""), ("data/generated/labels.csv", "")]);
        assert!(is_generated(&dir.path().join("src/__generated__")));
        assert!(!is_generated(&dir.path().join("data/generated")));
    }

    /// Whether nobody would miss `path` in a checkout with the given files.
    fn is_replaceable(files: &[&str], path: &str, is_inside: bool) -> bool {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &files.iter().map(|file| (*file, "")).collect::<Vec<_>>());
        can_be_made_again(&dir.path().join(path), is_inside)
    }

    #[test]
    fn common_names_are_replaceable_only_next_to_what_things_are_built_from() {
        for (beside, path, expected) in [
            ("web/package.json", "web/public", true),
            ("package.json", "storage/public", false),
            (".git/HEAD", "out", false),
            ("settings.gradle", "build", true),
            ("setup.py", "dist", true),
            ("setup.py", "out", false),
            ("shop.cabal", "dist", true),
            ("config.toml", "public", true),
            ("config.toml", "out", false),
            ("other/build/CMakeCache.txt", "other/build", true),
        ] {
            assert_eq!(is_replaceable(&[beside, &format!("{path}/a")], path, false), expected, "{path} with {beside}");
        }
    }

    #[test]
    fn data_is_not_replaceable_among_things_that_are() {
        let prisma =
            ["client.ts", "schema.prisma", "package.json", "engine.dylib.node"].map(|name| format!("gen/{name}"));
        assert!(is_replaceable(&prisma.each_ref().map(String::as_str), "gen", false));
        assert!(!is_replaceable(&["gen/make.py", "gen/labels.csv"], "gen", false));
        assert!(!is_replaceable(&["model.pb"], "model.pb", false));
        // Environments beside such data are recognised by themselves.
        let direnv = [".direnv/CACHEDIR.TAG", ".direnv/postgres/PG_VERSION", ".direnv/python-3.15/pyvenv.cfg"];
        assert!(!is_replaceable(&direnv, ".direnv", false));
        assert!(is_replaceable(&direnv, ".direnv/python-3.15", true));
    }

    #[test]
    fn what_routers_generate_is_replaceable() {
        for (name, file) in [(".react-router", ".react-router/types/routes.ts"), (".tanstack", ".tanstack/tmp/a")] {
            assert!(is_replaceable(&[file], name, false), "{name}");
        }
    }

    #[test]
    fn a_script_is_replaceable_only_with_a_name_that_no_generator_has_itself() {
        for name in ["user.pb.go", "user_pb2.py", "user_pb2_grpc.py", "routes.gen.ts", "api_generated.ts"] {
            assert!(is_replaceable(&[name], name, false), "{name}");
        }
        for name in ["data_gen.py", "load-gen.go", "codegen.ts", "graphql.codegen.ts", "api_codegen.py", "autogen.sh"] {
            assert!(!is_replaceable(&[name], name, false), "{name}");
        }
    }

    #[test]
    fn a_log_in_an_ignored_directory_may_be_the_result_of_an_experiment() {
        assert!(is_replaceable(&["debug.log"], "debug.log", false));
        assert!(!is_replaceable(&["runs/1.log"], "runs/1.log", true));
    }

    #[test]
    fn what_only_has_the_name_of_an_object_is_not_replaceable() {
        assert!(is_replaceable(&["a.d", "a.o"], "a.d", false));
        // A script for DTrace, and a three-dimensional model.
        assert!(!is_replaceable(&["trace.d"], "trace.d", false));
        assert!(!is_replaceable(&["chair.obj"], "chair.obj", false));
    }

    #[test]
    fn changes_on_a_shelf_of_an_editor_are_not_replaceable() {
        assert!(!is_replaceable(&[".idea/shelf/a.patch"], ".idea/shelf", false));
        assert!(is_replaceable(&[".idea/workspace.xml"], ".idea/workspace.xml", false));
    }

    #[test]
    fn an_empty_database_and_a_part_of_a_copy_are_replaceable() {
        assert!(is_replaceable(&["dev.db"], "dev.db", false));
        assert!(is_replaceable(&["data/.agentree-part-dev.db/dev.db-wal"], "data/.agentree-part-dev.db", true));
        // Somebody is just filling it.
        assert!(!is_replaceable(&["dev.db", "dev.db-wal"], "dev.db", false));
    }

    #[test]
    fn what_was_built_for_dotnet_breaks_together_with_its_lists() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("shop.csproj", ""), ("bin/a", ""), ("obj/a", "")]);
        assert!(["bin", "obj"].iter().all(|name| breaks_when_moved(&dir.path().join(name), Kind::Dir)));
    }

    #[test]
    fn cmake_directories_break_when_moved() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("out/CMakeCache.txt", "")]);
        assert!(breaks_when_moved(&dir.path().join("out"), Kind::Dir));
    }

    /// The launchers of Python are texts elsewhere, which can be corrected.
    #[test]
    fn some_environments_break_when_moved() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[(".venv/pyvenv.cfg", ""), (".pixi/envs/default/a", "")]);
        let breaks = |path: &str| breaks_when_moved(&dir.path().join(path), Kind::Dir);
        assert_eq!([".venv", ".pixi", ".pixi/envs"].map(breaks), [cfg!(windows), false, true]);
    }

    #[test]
    fn records_of_running_programs_belong_to_the_branch() {
        for path in [
            ".next/dev/lock",
            ".nuxt/nuxt.lock",
            ".nuxt/nitro.json",
            ".dmypy.json",
            ".nrepl-port",
            ".shadow-cljs/cli-repl.port",
            "project/target/active.json",
            "public/hot",
            "storage/logs/octane-server-state.json",
        ] {
            assert!(belongs_to_branch(&Path::new("/x").join(path), Kind::File), "{path}");
        }
        for path in ["some/lock", ".output/nitro.json", "data/active.json", "data/hot", "report.json"] {
            assert!(!belongs_to_branch(&Path::new("/x").join(path), Kind::File), "{path}");
        }
        for path in [".vagrant", ".direnv"] {
            assert!(belongs_to_branch(&Path::new("/x").join(path), Kind::Dir), "{path}");
        }
    }

    #[test]
    fn a_record_of_a_running_program_is_replaceable_but_not_that_of_a_virtual_machine() {
        assert!(is_replaceable(&["public/hot"], "public/hot", false));
        assert!(is_replaceable(&[".dmypy.json"], ".dmypy.json", false));
        assert!(!is_replaceable(&[".vagrant/machines/default/virtualbox/id"], ".vagrant", false));
        // A directory of the same name is something else.
        assert!(!is_replaceable(&["web/public/hot/a.png"], "web/public/hot", false));
    }
}
