//! Makes copied files work at their new place.
//!
//! Virtual environments, launchers written by package managers, and various state files contain the
//! absolute path of the checkout. A copy of them silently runs code from the original.

use crate::db::sqlite;
use crate::fsx::{self, Kind, children};
use crate::git;
pub use crate::needles::Needles;
use crate::par;
use crate::path::{canonical, file_name, normalize};
use crate::policy::{self, Class};
use crate::{cargo, compiled, procs};
use anyhow::{Context, Result};
use memchr::memrchr2;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// How much of a file shows whether it is a text.
const HEAD: u64 = 4096;
/// How much of a file is read at once. A text or a database of this size is searched completely.
const PIECE: u64 = 4 << 20;
/// How much of a larger text is searched. Who writes his own place into a file does so near the top, and everything else
/// of such a size is data.
const TOP: u64 = 64 << 10;
/// A program that writes down that it is running needs no more than this.
const RECORD_LIMIT: usize = 4096;
/// The first line of a script may not be longer than this on Linux; macOS allows more.
const SHEBANG_LIMIT: usize = 127;

/// What in the main checkout depends on where it is. Paths are absolute.
#[derive(Debug, Default)]
pub struct Findings {
    /// Must not be in a copy.
    pub remove: Vec<PathBuf>,
    /// Programs, libraries and object files that have the path compiled in.
    pub programs: Vec<PathBuf>,
    /// Worktrees of other repositories. A copy would have the same branch and the same index as the original.
    pub worktrees: Vec<PathBuf>,
    /// Text files that mention the path of the checkout.
    pub texts: Vec<PathBuf>,
    /// Links that would lead to another place than they should.
    links: Vec<Link>,
    /// Files that are named like SQLite databases, and databases with a log, a journal or an index beside them. Such a file
    /// leads to its database also if that is gone, or if git does not ignore it.
    pub databases: Vec<PathBuf>,
    /// Cargo's build directories.
    pub cargo: Vec<PathBuf>,
    /// What compilers have made, here or elsewhere, outside of packages and caches.
    pub compiled: Vec<PathBuf>,
    /// Empty files there. Make knows by their time that something was done.
    pub marks: Vec<PathBuf>,
}

#[derive(Debug)]
struct Link {
    path: PathBuf,
    /// Where it leads in the main checkout, or outside.
    destination: PathBuf,
}

impl Findings {
    /// Keeps only findings for which `wanted` returns true.
    pub fn retain(&mut self, wanted: &dyn Fn(&Path) -> bool) {
        let Self { remove, programs, worktrees, texts, links, databases, cargo, compiled, marks } = self;
        for list in [remove, programs, worktrees, texts, databases, cargo, compiled, marks] {
            list.retain(|path| wanted(path));
        }
        links.retain(|link| wanted(&link.path));
    }
}

/// Collects findings from several threads.
struct Scan<'a> {
    root: &'a Path,
    /// Missing if the checkout keeps its path.
    needles: Option<&'a Needles>,
    /// Absolute paths that nobody is interested in.
    skip: &'a BTreeSet<PathBuf>,
    found: Mutex<Findings>,
    /// Numbers of the processes that work in the checkout. Few projects need them.
    processes: OnceLock<Vec<u32>>,
}

/// Examines the ignored paths of the main checkout, given relative to its top. `skip` are absolute paths that are not
/// copied: they can contain other checkouts, and gigabytes of data.
pub fn scan(needles: &Needles, ignored: &[PathBuf], skip: &BTreeSet<PathBuf>) -> Findings {
    examine(needles.root(), Some(needles), ignored, skip)
}

/// The same for any checkout. Without `needles`, it keeps its path, and only what must not get to another branch is found.
pub fn examine(root: &Path, needles: Option<&Needles>, ignored: &[PathBuf], skip: &BTreeSet<PathBuf>) -> Findings {
    let scan = Scan { root, needles, skip, found: Mutex::new(Findings::default()), processes: OnceLock::new() };
    let is_wanted = |path: &PathBuf| !path.ancestors().any(|dir| skip.contains(dir));
    let seeds: Vec<PathBuf> = ignored.iter().map(|path| root.join(path)).filter(is_wanted).collect();
    par::run(par::io_threads(), seeds, |path, more| {
        if let Ok(meta) = fsx::meta(&path) {
            scan.visit(&path, meta.kind, meta.size, more);
        }
    });
    let mut found = scan.found.into_inner().unwrap_or_default();
    // Each of its files leads to a database.
    found.databases.sort_unstable();
    found.databases.dedup();
    found
}

impl Scan<'_> {
    fn add(&self, list: impl Fn(&mut Findings) -> &mut Vec<PathBuf>, path: &Path) {
        list(&mut par::lock(&self.found)).push(path.to_path_buf());
    }

    fn must_go(&self, path: &Path, kind: Kind) -> bool {
        if self.needles.is_some() {
            policy::breaks_when_moved(path, kind)
        } else {
            policy::belongs_to_branch(path, kind)
        }
    }

    /// Whether a text file mentions the path of the checkout.
    fn mentions_root(&self, path: &Path) -> bool {
        let is_mentioned = |start: Vec<u8>, needles: &Needles| is_text(&start) && needles.occur_in(&start);
        self.needles.is_some_and(|needles| beginning(path).is_ok_and(|start| is_mentioned(start, needles)))
    }

    fn visit(&self, path: &Path, kind: Kind, size: u64, more: &mut Vec<PathBuf>) {
        if self.skip.contains(path) {
            return;
        }
        if self.must_go(path, kind) {
            let survivors: Vec<_> = children(path).into_iter().filter(|child| policy::survives_move(child)).collect();
            if survivors.is_empty() {
                return self.add(|found| &mut found.remove, path);
            }
            for child in children(path).into_iter().filter(|child| !survivors.contains(child)) {
                self.add(|found| &mut found.remove, &child);
            }
            return;
        }
        match kind {
            Kind::Link => self.visit_link(path),
            Kind::File => self.visit_file(path, size),
            Kind::Other => {}
            // DVC names each file in there by the hash of its contents, so these must stay the same.
            Kind::Dir if path.ends_with(".dvc/cache") => {}
            Kind::Dir => match policy::class_of(path) {
                Class::Settings | Class::Output => more.extend(children(path)),
                Class::Cache => self.visit_cache(path, more),
                Class::Dependencies if policy::is_venv(path) => self.visit_environment(path),
                // PDM puts one there for each version of Python.
                Class::Dependencies if path.ends_with("__pypackages__") => {
                    children(path).iter().for_each(|version| self.visit_environment(version));
                }
                Class::Dependencies => self.visit_packages(path, more),
            },
        }
    }

    fn visit_link(&self, path: &Path) {
        let Ok(target) = fs::read_link(path) else { return };
        let dir = path.parent().unwrap_or(path);
        let place = normalize(&dir.join(&target));
        // A way out of the checkout can lead back into it: through a directory that has two names, or through the
        // links that a package manager keeps for all projects.
        let end = if place.starts_with(self.root) { None } else { canonical(&place).ok() };
        let destination = end.filter(|end| end.starts_with(self.root)).unwrap_or(place);
        if !destination.starts_with(self.root) && path.file_name().is_some_and(sqlite::has_usual_name) {
            // All checkouts would write to the same database.
            return self.add(|found| &mut found.databases, path);
        }
        let Some(needles) = self.needles else { return };
        if normalize(&needles.moved(dir).join(target)) != needles.moved(&destination) {
            par::lock(&self.found).links.push(Link { path: path.to_path_buf(), destination });
        }
    }

    fn visit_file(&self, path: &Path, size: u64) {
        let database = sqlite::database_of(path);
        let is_named_so = database.file_name().is_some_and(sqlite::has_usual_name);
        if is_named_so || (database != path && sqlite::is_database(&database)) {
            return self.add(|found| &mut found.databases, &database);
        }
        let dir = path.parent().unwrap_or(path);
        if path.ends_with(".git")
            && let Ok(admin) = git::git_dir(dir)
        {
            if admin.starts_with(self.root.join(".git")) {
                // Git has left it where another branch has a submodule. In a copy, it would lead nowhere.
                return self.add(|found| &mut found.remove, path);
            }
            if !admin.starts_with(self.root) && fsx::exists(&admin) {
                return self.add(|found| &mut found.worktrees, dir);
            }
        }
        let Some(needles) = self.needles else { return };
        if size == 0 {
            return self.add(|found| &mut found.marks, path);
        }
        if is_opaque(path) {
            return;
        }
        let Ok(start) = beginning(path) else { return };
        let is_compiled = compiled::is_compiled(&start);
        if is_compiled || policy::is_object(path) {
            self.add(|found| &mut found.compiled, path);
        }
        if is_text(&start) {
            if start.len() <= RECORD_LIMIT && self.names_process(&start) {
                self.add(|found| &mut found.remove, path);
            } else if needles.occur_in(&start) {
                self.add(|found| &mut found.texts, path);
            }
        } else if is_compiled && !self.is_of_conda(path) && cargo::uses_path(needles, path) {
            self.add(|found| &mut found.programs, path);
        }
    }

    /// The same for a file that a package manager has written. It does not compile anything for one project only.
    fn visit_launcher(&self, path: &Path, size: u64) {
        if size > 0 && !is_opaque(path) && self.mentions_root(path) {
            self.add(|found| &mut found.texts, path);
        }
    }

    /// Whether a text has the number of a process that works in the checkout. Such a file is for programs that want to ask
    /// or stop that process.
    fn names_process(&self, text: &[u8]) -> bool {
        let numbers = process_numbers(&String::from_utf8_lossy(text));
        let here = || procs::working_in(self.root).iter().map(|process| process.pid).collect();
        !numbers.is_empty() && self.processes.get_or_init(here).iter().any(|process| numbers.contains(process))
    }

    /// Whether something is in an environment of conda, which writes the path of the environment into programs for the
    /// sake of files that are the same in the copy. Without these programs, the environment could not be used.
    fn is_of_conda(&self, path: &Path) -> bool {
        let mut above = path.ancestors().skip(1).take_while(|dir| dir.starts_with(self.root));
        above.any(|dir| fsx::exists(&dir.join("conda-meta")))
    }

    /// Caches are left to their tools, except for parts that are known to break.
    fn visit_cache(&self, path: &Path, more: &mut Vec<PathBuf>) {
        if cargo::is_target(path) {
            self.add(|found| &mut found.cargo, path);
        }
        if path.ends_with("cache") {
            // Next.js has other things than caches in its cache.
            more.extend(children(path).into_iter().filter(|child| self.must_go(child, Kind::Dir)));
        }
        if self.mentions_root(&path.join("build.ninja")) {
            // It would build the sources of the main checkout.
            return self.add(|found| &mut found.remove, path);
        }
        match path.file_name().and_then(OsStr::to_str) {
            // These contain virtual environments.
            Some(".tox" | ".nox") => more.extend(children(path).into_iter().filter(|child| policy::is_venv(child))),
            Some(".gradle") => more.extend(children(path).into_iter().filter(|child| child.is_dir())),
            Some("build") => {
                more.extend(children(path).into_iter().filter(|child| self.must_go(child, Kind::Dir)));
                more.push(path.join("generated/autolinking"));
            }
            Some(".nx") => more.push(path.join("workspace-data")),
            Some("workspace-data") => {
                let is_database = |child: &PathBuf| child.file_name().is_some_and(sqlite::has_usual_name);
                let (databases, others): (Vec<_>, Vec<_>) = children(path).into_iter().partition(is_database);
                databases.iter().for_each(|database| self.add(|found| &mut found.databases, database));
                more.extend(others.into_iter().filter(|child| child.ends_with("d")));
            }
            Some("d") => more.push(path.join("server-process.json")),
            Some("target") => more.push(path.join("active.json")),
            Some("__pycache__") => {
                let compiled = children(path).into_iter().filter(|child| self.must_go(child, Kind::File));
                compiled.for_each(|child| self.add(|found| &mut found.remove, &child));
            }
            _ => {}
        }
    }

    /// Looks at what leads to the interpreter or to the sources of the project in packages for Python.
    fn visit_environment(&self, dir: &Path) {
        let mut files = vec![dir.join("pyvenv.cfg")];
        files.extend(children(&dir.join("bin")));
        files.extend(children(&dir.join("share/jupyter/kernels")).iter().map(|kernel| kernel.join("kernel.json")));
        let library = dir.join("lib");
        let versions = children(&library).into_iter().map(|version| version.join("site-packages"));
        for packages in versions.chain([library]) {
            for item in fsx::list(&packages).unwrap_or_default() {
                let (package, name) = (packages.join(&item.name), item.name.to_string_lossy());
                let is_record = [".pth", ".start", ".egg-link"].iter().any(|end| name.ends_with(end));
                let origin = package.join("direct_url.json");
                if name.ends_with(".dist-info") && fsx::exists(&origin) {
                    // Poetry writes down where the files of the project itself are. The next installation deletes them there.
                    files.extend([origin, package.join("RECORD")]);
                } else if is_record || name.contains("_editable") || item.meta.kind == Kind::Link {
                    files.push(package);
                }
            }
        }
        for file in files {
            match fsx::meta(&file) {
                Ok(meta) if meta.kind == Kind::File => self.visit_launcher(&file, meta.size),
                Ok(meta) if meta.kind == Kind::Link => self.visit_link(&file),
                _ => {}
            }
        }
    }

    /// Looks at launchers, state files and links in a directory of installed packages, but not at the
    /// packages themselves, of which there can be hundreds of thousands of files. A package behind a link has its
    /// place elsewhere: in the project, where it is examined as well, or with somebody else.
    fn visit_packages(&self, dir: &Path, more: &mut Vec<PathBuf>) {
        for item in fsx::list(dir).unwrap_or_default() {
            let path = dir.join(&item.name);
            let name = item.name.to_string_lossy();
            match item.meta.kind {
                Kind::Link => self.visit_link(&path),
                Kind::File if name.starts_with('.') => self.visit_launcher(&path, item.meta.size),
                Kind::Dir if self.must_go(&path, Kind::Dir) => self.visit(&path, Kind::Dir, 0, more),
                // Launchers, the store of a package manager, or the packages of one owner.
                Kind::Dir if name.starts_with(['.', '@']) || dir.ends_with("vendor") => {
                    for item in fsx::list(&path).unwrap_or_default() {
                        let path = path.join(&item.name);
                        match item.meta.kind {
                            Kind::Link => self.visit_link(&path),
                            Kind::File => self.visit_launcher(&path, item.meta.size),
                            // A store has one for the packages that all others may use.
                            Kind::Dir if item.name == "node_modules" => more.push(path),
                            Kind::Dir => more.push(path.join("node_modules")),
                            Kind::Other => {}
                        }
                    }
                }
                Kind::Dir => more.push(path.join("node_modules")),
                _ => {}
            }
        }
    }
}

/// Whether a Python environment of the checkout `top` has a package that meson-python compiles when it is imported, but
/// not the directory for that. It works only at the path where it was made.
pub fn lacks_build(venv: &Path, top: &Path) -> bool {
    let packages = children(&venv.join("lib")).into_iter().flat_map(|version| children(&version.join("site-packages")));
    let loaders = packages.filter(|path| file_name(path).ends_with("_editable_loader.py"));
    loaders.filter_map(|loader| fs::read_to_string(loader).ok()).any(|text| {
        let mut strings = text.split(['\'', '"']).map(Path::new);
        strings.any(|path| path.starts_with(top) && !fsx::exists(path))
    })
}

/// Files that never contain a path that matters, or in which none can be changed: in those of Redis, the length of each
/// value is in front of it.
fn is_opaque(path: &Path) -> bool {
    const EXTENSIONS: [&str; 19] = [
        "aof", "br", "css", "gif", "gz", "ico", "jpeg", "jpg", "log", "map", "mp4", "pdf", "png", "pyc", "ttf", "wasm",
        "webp", "woff", "woff2",
    ];
    policy::is_one_of(path, &EXTENSIONS)
}

/// What a file begins with. There can be thousands of files that are not texts, so not more is read of them than is
/// needed to see what they are.
fn beginning(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut start = Vec::new();
    (&file).take(HEAD).read_to_end(&mut start)?;
    if is_text(&start) {
        let is_large = file.metadata()?.len() > PIECE;
        file.take(if is_large { TOP } else { PIECE }).read_to_end(&mut start)?;
    }
    Ok(start)
}

fn is_text(start: &[u8]) -> bool {
    !start[..start.len().min(HEAD as usize)].contains(&0)
}

/// Whether a copied database has paths that lead to the original of the checkout.
pub fn leads_back(needles: &Needles, database: &Path) -> bool {
    let is_in = |part: PathBuf| {
        let mut start = Vec::new();
        let read = File::open(part).and_then(|file| file.take(PIECE).read_to_end(&mut start));
        read.is_ok() && needles.ends(&start).next().is_some()
    };
    // What was written last may only be in the log.
    sqlite::files_of(database).into_iter().any(is_in)
}

/// Numbers in a text that may be those of processes: the whole text, or the value of something that is called `pid`,
/// `masterProcessId` or the like.
fn process_numbers(text: &str) -> Vec<u32> {
    let text = text.to_ascii_lowercase();
    let value = |rest: &str| {
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ':' | '='));
        rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    };
    let names = ["pid", "processid", "process_id"].into_iter().flat_map(|name| text.match_indices(name));
    let named = names.filter_map(|(at, name)| value(&text[at + name.len()..]));
    text.trim().parse().ok().into_iter().chain(named).collect()
}

/// Rewrites the text files among the findings in the copy of the checkout at `to`.
///
/// Modification times stay, so that tools do not take the files for changed. Python source is the
/// exception: its compiled form is only made anew if the time or the size differs.
pub fn apply(needles: &Needles, findings: &Findings, to: &Path) -> Result<()> {
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    par::run(par::io_threads(), findings.texts.iter().collect(), |path: &PathBuf, _| {
        if let Ok(rel) = path.strip_prefix(needles.root())
            && let Err(error) = rewrite(needles, &to.join(rel))
        {
            par::lock(&failure).get_or_insert(error);
        }
    });
    for link in &findings.links {
        if let Ok(path) = link.path.strip_prefix(needles.root()) {
            redirect(&to.join(path), &needles.moved(&link.destination))?;
        }
    }
    par::lock(&failure).take().map_or(Ok(()), Err)
}

/// Makes a link lead to `target`.
pub fn redirect(link: &Path, target: &Path) -> Result<()> {
    if fs::read_link(link).is_ok_and(|old| old != target) {
        let context = || format!("cannot link {}", link.display());
        let temporary = link.with_file_name(format!(".{}.agentree", file_name(link)));
        fsx::make_link(target, link, &temporary).with_context(context)?;
        fsx::remove(link)?;
        fsx::rename(&temporary, link).with_context(context)?;
    }
    Ok(())
}

/// Rewrites a text file.
pub fn rewrite(needles: &Needles, path: &Path) -> Result<()> {
    let context = || format!("cannot rewrite {}", path.display());
    // What is behind a link is not the copy but the original.
    let Some(meta) = fsx::meta(path).ok().filter(|meta| meta.kind == Kind::File) else {
        return Ok(());
    };
    if meta.size > PIECE {
        fsx::replace_copy(path, None, &meta, &|new| write_changed(needles, path, new)).with_context(context)?;
    } else {
        let mut text = Vec::new();
        write_changed(needles, path, &mut text).with_context(context)?;
        // A new file takes longer. It is needed if this one is protected, or if it has another name somewhere else.
        if meta.links > 1 || fs::write(path, &text).is_err() {
            fsx::replace_copy(path, None, &meta, &|new| new.write_all(&text)).with_context(context)?;
        }
    }
    if path.extension() != Some(OsStr::new("py")) {
        fsx::set_mtime(path, meta.mtime).with_context(context)?;
    }
    Ok(())
}

/// Writes a text as it has to be at the new place.
fn write_changed(needles: &Needles, path: &Path, new: &mut dyn Write) -> io::Result<()> {
    let old = File::open(path)?;
    let mut text = Vec::new();
    let mut is_beginning = true;
    loop {
        let is_all = (&old).take(PIECE).read_to_end(&mut text)? == 0;
        // No path goes on behind the end of a line or behind a quote.
        let end = if is_all { text.len() } else { memrchr2(b'\n', b'"', &text).map_or(0, |at| at + 1) };
        let mut piece = needles.replace(&text[..end]);
        if cfg!(unix) && is_beginning {
            piece = shorten_shebang(piece);
        }
        new.write_all(&piece)?;
        if is_all {
            return Ok(());
        }
        is_beginning &= end == 0;
        text.drain(..end);
    }
}

/// Replaces a first line that is too long for the system by one that starts the interpreter through
/// the shell. pip and uv do the same.
fn shorten_shebang(text: Vec<u8>) -> Vec<u8> {
    let end = text.iter().position(|b| *b == b'\n').unwrap_or(text.len());
    let line = &text[..end];
    let is_python = line.windows(6).any(|part| part == b"python");
    if !line.starts_with(b"#!/") || line.len() <= SHEBANG_LIMIT || !is_python {
        return text;
    }
    // The shell reads the second line as a command, Python reads lines two and three as a string.
    let mut out = b"#!/bin/sh\n'''exec' '".to_vec();
    out.extend_from_slice(&line[2..]);
    out.extend_from_slice(b"' \"$0\" \"$@\"\n' '''");
    out.extend_from_slice(&text[end..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    /// Paths relative to `top` with slashes, in order.
    fn names(top: &Path, paths: &[PathBuf]) -> Vec<String> {
        let relative = paths.iter().filter_map(|path| path.strip_prefix(top).ok());
        let mut names: Vec<String> = relative.map(|path| path.to_string_lossy().replace('\\', "/")).collect();
        names.sort();
        names
    }

    /// Creates a checkout, scans and copies it, and returns both places.
    fn moved(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, Findings) {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("shop"), dir.path().join("shop-1"));
        let root = from.to_str().unwrap();
        for (path, text) in files {
            write(&from, &[(path, &text.replace("ROOT", root))]);
        }
        let needles = Needles::new(&from, &to);
        let ignored: Vec<PathBuf> = fsx::list(&from).unwrap().into_iter().map(|item| item.name.into()).collect();
        let findings = scan(&needles, &ignored, &BTreeSet::new());
        fsx::replicate(&from, &to, &fsx::Replicate::default()).unwrap();
        apply(&needles, &findings, &to).unwrap();
        (dir, to, findings)
    }

    #[test]
    fn apply_rewrites_launchers_of_nested_packages() {
        let shim = "node_modules/.pnpm/a@1/node_modules/a/node_modules/.bin/a";
        let (_dir, to, _) = moved(&[(shim, "#!/bin/sh\nexport NODE_PATH=\"ROOT/node_modules\"\n")]);
        let expected = format!("#!/bin/sh\nexport NODE_PATH=\"{}/node_modules\"\n", to.display());
        assert_eq!(fs::read_to_string(to.join(shim)).unwrap(), expected);
    }

    /// The path of the sources, of an interpreter for Jupyter, and of the sources where PDM installs without an
    /// environment.
    #[cfg(unix)]
    #[test]
    fn apply_rewrites_an_editable_install() {
        let files = [
            ".venv/lib/python3.15/site-packages/_shop.pth",
            ".venv/share/jupyter/kernels/shop/kernel.json",
            "__pypackages__/3.15/lib/_editable_impl_shop.pth",
        ];
        let texts = files.map(|file| (file, "ROOT/src\n"));
        let (_dir, to, _) = moved(&[&[(".venv/pyvenv.cfg", "")][..], &texts].concat());
        for file in files {
            assert_eq!(fs::read_to_string(to.join(file)).unwrap(), format!("{}/src\n", to.display()), "{file}");
        }
    }

    /// Some have all in one line, and some have a path where a piece ends.
    #[test]
    fn apply_corrects_all_of_a_large_text() {
        let long = "x".repeat(5 << 20);
        for (file, text) in [
            ("one-line.json", format!("[\"ROOT/a\", \"{long}\", \"ROOT/b\"]")),
            ("only-paths.txt", format!("ROOT/{}\n", "x".repeat(400)).repeat(12_000)),
            ("no-end", format!("ROOT/a {long} ROOT/b")),
        ] {
            let (_dir, to, _) = moved(&[(file, &text)]);
            let found = fs::read_to_string(to.join(file)).unwrap();
            assert!(found == text.replace("ROOT", to.to_str().unwrap()), "{file}");
        }
    }

    /// There can be thousands of such files, and reading them would take longer than everything else.
    #[test]
    fn scan_only_looks_at_the_top_of_large_data() {
        let lines = "1,2\n".repeat(700_000);
        let (_dir, _, found) = moved(&[("data.csv", &format!("{lines}ROOT/a.png\n{lines}"))]);
        assert!(found.texts.is_empty());
    }

    /// The name of a file can depend on its contents, and in the log of Redis, the length of each value is in front of it.
    #[test]
    fn apply_keeps_data_that_would_not_fit_anymore() {
        for (path, text) in [
            (".dvc/cache/files/md5/86/bce4d9", "ROOT/image.png\n"),
            ("data/appendonlydir/appendonly.aof.1.incr.aof", "*2\r\n$3\r\nGET\r\n$25\r\nROOT/data\r\n"),
        ] {
            let (dir, to, _) = moved(&[(path, text)]);
            let [copy, original] = [to, dir.path().join("shop")].map(|top| fs::read_to_string(top.join(path)).unwrap());
            assert_eq!(copy, original);
        }
    }

    /// Go protects its directory of modules, and in the Finder somebody can lock a file.
    #[cfg(unix)]
    #[test]
    fn apply_rewrites_the_copies_of_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("shop"), dir.path().join("shop-1"));
        let text = |top: &Path| format!("DATA={}/data\n", top.display());
        write(&from, &[(".env", &text(&from)), ("modules/a", &text(&from))]);
        let run = |program: &str, how: &str, path: &str| {
            assert!(std::process::Command::new(program).args([how]).arg(from.join(path)).status().unwrap().success());
        };
        let protect = |mode: &str, flag: &str| {
            run("chmod", mode, "modules");
            if cfg!(target_os = "macos") {
                run("chflags", flag, ".env");
            }
        };
        run("chmod", "444", "modules/a");
        protect("555", "uchg");
        let needles = Needles::new(&from, &to);
        fsx::replicate(&from, &to, &fsx::Replicate { clones: true, ..Default::default() }).unwrap();
        let done = apply(&needles, &scan(&needles, &[".env".into(), "modules".into()], &BTreeSet::new()), &to);
        protect("755", "nouchg");
        done.unwrap();
        assert_eq!(
            [".env", "modules/a"].map(|path| fs::read_to_string(to.join(path)).unwrap()),
            [text(&to), text(&to)]
        );
    }

    /// The other name may be the original.
    #[cfg(unix)]
    #[test]
    fn apply_never_changes_a_file_that_has_another_name_elsewhere() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("shop"), dir.path().join("shop-1"));
        let text = |top: &Path| format!("DATA={}/data\n", top.display());
        write(&from, &[("free/a", &text(&from)), ("protected/a", &text(&from))]);
        fsx::replicate(&from, &to, &fsx::Replicate::default()).unwrap();
        for name in ["free", "protected"] {
            fs::hard_link(to.join(name).join("a"), dir.path().join(name)).unwrap();
        }
        let set = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        set(&dir.path().join("protected"), 0o444);
        set(&to.join("protected"), 0o555);
        let needles = Needles::new(&from, &to);
        let done = apply(&needles, &scan(&needles, &["free".into(), "protected".into()], &BTreeSet::new()), &to);
        set(&to.join("protected"), 0o755);
        assert!(done.is_err() && fs::read_to_string(to.join("free/a")).unwrap() == text(&to));
        for name in ["free", "protected"] {
            assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), text(&from), "{name}");
        }
        assert_eq!(fsx::meta(&dir.path().join("protected")).unwrap().mode & 0o777, 0o444);
    }

    /// Otherwise an installation in the copy would delete the files of the original.
    #[cfg(unix)]
    #[test]
    fn apply_rewrites_where_the_files_of_an_editable_package_are() {
        let [origin, record] = ["direct_url.json", "RECORD"]
            .map(|name| format!(".venv/lib/python3.15/site-packages/shop-1.0.dist-info/{name}"));
        let files = [(".venv/pyvenv.cfg", ""), (&origin, "{}"), (&record, "ROOT/shop.pth,sha256=x,1\n")];
        let (_dir, to, _) = moved(&files);
        assert_eq!(fs::read_to_string(to.join(&record)).unwrap(), format!("{}/shop.pth,sha256=x,1\n", to.display()));
    }

    #[test]
    fn apply_keeps_modification_times() {
        let (dir, to, _) = moved(&[("dist/a.json", "{\"root\": \"ROOT\"}")]);
        let time = |top: &Path| fsx::meta(&top.join("dist/a.json")).unwrap().mtime;
        assert_eq!(time(&to), time(&dir.path().join("shop")));
    }

    /// One link leads straight to a package of the project, another one by way of a link that Yarn has made elsewhere, and
    /// one leaves the checkout and comes back by its name.
    #[cfg(unix)]
    #[test]
    fn apply_corrects_links_that_end_in_the_checkout() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap();
        let (from, to) = (top.join("shop"), top.join("shop-1"));
        write(&from, &[("packages/a/index.js", ""), ("node_modules/b/index.js", "")]);
        symlink(from.join("packages/a"), top.join("registered")).unwrap();
        symlink(from.join("packages/a"), from.join("node_modules/a")).unwrap();
        symlink("../../registered", from.join("node_modules/c")).unwrap();
        symlink("../../shop/packages/a", from.join("node_modules/d")).unwrap();
        // These are right as they are.
        symlink("../packages/a", from.join("node_modules/e")).unwrap();
        symlink("../../registered-elsewhere", from.join("node_modules/f")).unwrap();
        // As made by `flit install --symlink`.
        let package = ".venv/lib/python3.15/site-packages/a";
        write(&from, &[(".venv/pyvenv.cfg", ""), (".venv/lib/python3.15/site-packages/b.py", "")]);
        symlink(from.join("packages/a"), from.join(package)).unwrap();
        let needles = Needles::new(&from, &to);
        let findings = scan(&needles, &["node_modules".into(), ".venv".into()], &BTreeSet::new());
        fsx::replicate(&from, &to, &fsx::Replicate::default()).unwrap();
        apply(&needles, &findings, &to).unwrap();
        for link in ["node_modules/a", "node_modules/c", "node_modules/d", package] {
            assert_eq!(fs::read_link(to.join(link)).unwrap(), to.join("packages/a"), "{link}");
        }
        for link in ["node_modules/e", "node_modules/f"] {
            assert_eq!(fs::read_link(to.join(link)).unwrap(), fs::read_link(from.join(link)).unwrap(), "{link}");
        }
    }

    /// Two packages of a workspace that use each other, and one of another project.
    #[cfg(unix)]
    #[test]
    fn scan_finds_nothing_behind_a_link_to_a_package() {
        let dir = tempfile::tempdir().unwrap();
        let (from, other) = (dir.path().join("shop"), dir.path().join("other"));
        let launcher = format!("#!/bin/sh\nexec {}/tool\n", from.display());
        for top in [from.join("packages/a"), from.join("packages/b"), other.clone()] {
            write(&top, &[("node_modules/.bin/tool", &launcher), ("node_modules/.vite/deps/x.js", "")]);
        }
        for (link, target) in [("a/node_modules/@shop/b", "../../../b"), ("b/node_modules/@shop/a", "../../../a")] {
            let link = from.join("packages").join(link);
            fs::create_dir(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        std::os::unix::fs::symlink(&other, from.join("packages/a/node_modules/@shop/other")).unwrap();
        let ignored = ["packages/a/node_modules", "packages/b/node_modules"].map(PathBuf::from);
        let found = scan(&Needles::new(&from, &dir.path().join("shop-1")), &ignored, &BTreeSet::new());
        assert_eq!(
            names(&from, &found.texts),
            ["packages/a/node_modules/.bin/tool", "packages/b/node_modules/.bin/tool"]
        );
        assert_eq!(names(&from, &found.remove), ["packages/a/node_modules/.vite", "packages/b/node_modules/.vite"]);
    }

    #[test]
    fn scan_reports_what_cannot_be_moved() {
        let (dir, _, findings) = moved(&[
            ("node_modules/.vite/deps/x.js", ""),
            ("tmp/server.pid", "1"),
            ("target/active.json", "{}"),
            (".bloop/shop.json", "{}"),
            // The directories of all native modules, as React Native has found them.
            ("android/build.gradle", ""),
            ("android/build/generated/autolinking/autolinking.json", "{}"),
            ("lib/meson.build", ""),
            ("lib/build/cp315/meson-info/intro.json", "{}"),
        ]);
        let expected = [
            ".bloop",
            "android/build/generated/autolinking",
            "lib/build/cp315",
            "node_modules/.vite",
            "target/active.json",
            "tmp/server.pid",
        ];
        assert_eq!(names(&dir.path().join("shop"), &findings.remove), expected);
    }

    /// Messages name sources. A package manager does not compile the path of one project into what it installs for all, and
    /// an environment of conda could not be used without its programs.
    #[test]
    fn scan_reports_programs_that_use_the_path() {
        // A static library. Its only member is longer than the file, so that everything belongs to it.
        let program = |text: &str| format!("!<arch>\n{:<48}{:<10}`\nROOT{text}\0", "a.o/", 9999);
        let (uses_it, only_names_it) = (program("/data"), program("/a.o"));
        let (dir, _, findings) = moved(&[
            ("bin/tool", &uses_it),
            ("bin/other", &only_names_it),
            ("bin/checked", &program("/include/half.hhassertion failed")),
            ("include/half.hh", ""),
            ("bin/solver", &program("/src/solver.f90At line 7 of file")),
            ("src/solver.f90", ""),
            ("bin/parser", &program("/src/grammar.ysyntax error")),
            ("src/grammar.y", ""),
            ("bin/server", &program("/src/server.cppmassertion failed")),
            ("src/server.cppm", ""),
            ("bin/flow", &program("/src/flow.Hinvalid argument")),
            ("src/flow.H", ""),
            ("node_modules/.bin/tool", &uses_it),
            ("environment/conda-meta/history", ""),
            ("environment/bin/tool", &uses_it),
        ]);
        assert_eq!(names(&dir.path().join("shop"), &findings.programs), ["bin/tool"]);
    }

    /// Whether `scan` reports a program that begins like this and has the path of the checkout somewhere.
    fn is_reported(name: &str, start: &[u8], path_at: usize) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let mut data = start.to_vec();
        data.resize(path_at, 0);
        data.extend(format!("{}/data", dir.path().display()).bytes());
        data.resize(3000, 0);
        fs::write(dir.path().join(name), data).unwrap();
        let needles = Needles::new(dir.path(), Path::new("/elsewhere"));
        !scan(&needles, &[name.into()], &BTreeSet::new()).programs.is_empty()
    }

    /// A file for macOS can have a program for each of several processors. This one has them at 1000 and 2000. A class of
    /// Java, which begins in the same way, may name the file that it was made from.
    #[test]
    fn scan_looks_into_every_program_in_a_file() {
        let table = [0xcafe_babe, 2, 0, 0, 1000, 500, 0, 0, 0, 2000, 500, 0].map(u32::to_be_bytes).concat();
        let found = [500, 1000, 1500, 2000, 2500].map(|at| is_reported("tool", &table, at));
        assert_eq!(found, [false, true, false, true, false]);
        assert!(!is_reported("Price.class", &[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52], 1000));
    }

    /// Programs look for it where it says that it is. Nobody reads that in a library that is loaded by its path. The one of
    /// a framework has no extension.
    #[test]
    fn scan_reports_a_library_for_macos_with_its_own_path() {
        // A header, a command that names nothing, and one with the path.
        let header = [0xfeed_facf, 0, 0, 0, 0, 1016, 0, 0];
        let start = [&header[..], &[0x1b, 16, 0, 0], &[0xd, 1000]].concat();
        let start: Vec<u8> = start.iter().flat_map(|number: &u32| number.to_le_bytes()).collect();
        let found = ["libprice.dylib", "Price", "price.node", "price.so"].map(|name| is_reported(name, &start, 64));
        assert_eq!(found, [true, true, false, false]);
    }

    /// A log is of no use without its database, also if that is gone.
    #[test]
    fn scan_finds_databases_by_their_names_and_by_their_logs() {
        let database = "SQLite format 3\0\x10\0\x02\x02";
        let (dir, _, findings) = moved(&[
            ("a.db", ""),
            ("a.db-shm", ""),
            ("gone.db-wal", ""),
            ("jobs", database),
            ("jobs-journal", ""),
            ("jobs-wal", ""),
            ("history", database),
            ("travel", ""),
            ("travel-journal", ""),
        ]);
        assert_eq!(names(&dir.path().join("shop"), &findings.databases), ["a.db", "gone.db", "jobs"]);
    }

    #[test]
    fn scan_does_not_look_into_what_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        write(dir.path(), &["data/a.txt", "data/raw/b.txt", "trees/x/c.txt"].map(|path| (path, root)));
        let needles = Needles::new(dir.path(), Path::new("/elsewhere"));
        let ignored = ["data/a.txt", "data/raw/b.txt", "trees"].map(PathBuf::from);
        let skip = ["data/raw", "trees/x"].map(|path| dir.path().join(path)).into();
        assert_eq!(scan(&needles, &ignored, &skip).texts, [dir.path().join("data/a.txt")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_long_first_line_still_starts_the_interpreter() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("d".repeat(120));
        fs::create_dir(&deep).unwrap();
        let python = deep.join("python3");
        // Stands in for Python: prints the script it is asked to run and its arguments.
        fs::write(&python, "#!/bin/sh\necho \"$@\"\n").unwrap();
        let script = dir.path().join("tool");
        let text = format!("#!{}\nprint('hello')\n", python.display());
        fs::write(&script, shorten_shebang(text.into_bytes())).unwrap();
        for path in [&python, &script] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let output = std::process::Command::new(&script).arg("x y").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{} x y\n", script.display()));
    }
}
