//! Dependencies that a package manager installs into the checkout.

use crate::fsx;
use crate::git::to_git;
use crate::index::{Entry, Index};
use crate::lock::Lock;
use crate::path::{from_git, normalize};
use crate::policy;
use crate::ports;
use crate::python::{self, Package};
use crate::shell::{self, quoted};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha1::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A family of package managers that install into the same place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ecosystem {
    JavaScript,
    Python,
    Ruby,
    Php,
    Elixir,
    Dart,
    CocoaPods,
    Terraform,
}

/// How to bring installed packages in line with a lockfile. None of these deletes everything first.
struct Manager {
    ecosystem: Ecosystem,
    lockfile: &'static str,
    /// Written at the end of an installation, relative to the directory with the lockfile.
    marker: &'static str,
    program: &'static str,
    arguments: &'static [&'static str],
}

const fn manager(
    ecosystem: Ecosystem,
    lockfile: &'static str,
    marker: &'static str,
    program: &'static str,
    arguments: &'static [&'static str],
) -> Manager {
    Manager { ecosystem, lockfile, marker, program, arguments }
}

/// In order of preference where a directory has more than one lockfile.
const MANAGERS: [Manager; 17] = {
    use Ecosystem::{CocoaPods, Dart, Elixir, JavaScript, Php, Python, Ruby, Terraform};
    const BUN: &[&str] = &["install", "--frozen-lockfile"];
    const NPM: &[&str] = &["install", "--no-audit", "--no-fund", "--prefer-offline"];
    [
        manager(
            JavaScript,
            "pnpm-lock.yaml",
            "node_modules/.modules.yaml",
            "pnpm",
            &["install", "--frozen-lockfile", "--prefer-offline"],
        ),
        manager(JavaScript, "bun.lock", "node_modules", "bun", BUN),
        manager(JavaScript, "bun.lockb", "node_modules", "bun", BUN),
        manager(JavaScript, "yarn.lock", "node_modules/.yarn-integrity", "yarn", &["install"]),
        manager(JavaScript, "npm-shrinkwrap.json", "node_modules/.package-lock.json", "npm", NPM),
        manager(JavaScript, "package-lock.json", "node_modules/.package-lock.json", "npm", NPM),
        manager(Python, "uv.lock", ".venv", "uv", &["sync", "--frozen", "--inexact"]),
        manager(Python, "poetry.lock", ".venv", "poetry", &["install", "--no-interaction"]),
        manager(Python, "pdm.lock", ".venv", "pdm", &["sync"]),
        manager(Python, "Pipfile.lock", ".venv", "pipenv", &["sync", "--dev"]),
        manager(Ruby, "Gemfile.lock", "vendor/bundle", "bundle", &["install"]),
        manager(Php, "composer.lock", "vendor/composer/installed.json", "composer", &["install", "--no-interaction"]),
        manager(Elixir, "mix.lock", "deps", "mix", &["deps.get"]),
        manager(Dart, "pubspec.lock", ".dart_tool/package_config.json", "dart", &["pub", "get"]),
        manager(CocoaPods, "Podfile.lock", "Pods/Manifest.lock", "pod", &["install"]),
        manager(Terraform, ".terraform.lock.hcl", ".terraform", "terraform", &["init", "-input=false"]),
        manager(Python, "requirements.txt", ".venv", "", &[]),
    ]
};

/// Files next to a lockfile that change what an installation does.
const SETTINGS: [&str; 15] = [
    ".node-version",
    ".npmrc",
    ".nvmrc",
    ".pnpmfile.cjs",
    ".python-version",
    ".ruby-version",
    ".tool-versions",
    ".yarnrc",
    ".yarnrc.yml",
    "bunfig.toml",
    "mise.toml",
    "pnpm-workspace.yaml",
    "setup.cfg",
    "setup.py",
    "uv.toml",
];

/// The parts of a `package.json` or `composer.json` that name packages.
const NEEDS: [&str; 6] =
    ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies", "require", "require-dev"];

/// Variables that point a package manager to the environment of another checkout.
const MISLEADING: [&str; 9] = [
    "BUNDLE_BIN_PATH",
    "BUNDLE_GEMFILE",
    "BUNDLE_LOCKFILE",
    "CONDA_PREFIX",
    "INIT_CWD",
    "PYTHONHOME",
    "RUBYOPT",
    "UV_PROJECT_ENVIRONMENT",
    "VIRTUAL_ENV",
];

/// A checkout, and what git knows about its files.
#[derive(Clone, Copy)]
pub struct Checkout<'a> {
    pub top: &'a Path,
    pub index: &'a Index,
}

/// The tracked files that decide what has to be installed.
struct Inputs<'a> {
    /// The lockfile, and what else a package manager reads.
    settings: Vec<&'a Entry>,
    /// What a script changes in installed packages, which a package manager does not notice.
    patches: Vec<&'a Entry>,
}

/// A directory with a lockfile, and the installed directories that depend on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// Relative to the top of the checkout.
    pub dir: PathBuf,
    /// Position in the list of package managers.
    manager: usize,
    /// Relative to the top of the checkout.
    pub installed: Vec<PathBuf>,
}

fn ecosystem_of(installed: &Path, top: &Path) -> Option<Ecosystem> {
    Some(match installed.file_name()?.to_str()? {
        "node_modules" | ".pnp.cjs" | ".pnp.loader.mjs" | ".pnp.data.json" | "cache" | "unplugged"
        | "install-state.gz" => Ecosystem::JavaScript,
        "bundle" => Ecosystem::Ruby,
        "vendor" => Ecosystem::Php,
        "deps" => Ecosystem::Elixir,
        ".dart_tool" => Ecosystem::Dart,
        "Pods" => Ecosystem::CocoaPods,
        ".terraform" => Ecosystem::Terraform,
        _ if crate::policy::is_venv(&top.join(installed)) => Ecosystem::Python,
        _ => return None,
    })
}

/// Groups installed directories by the lockfile that governs them.
///
/// Directories without a tracked lockfile are left out: nobody can say what should be in them.
pub fn projects(index: &Index, top: &Path, installed: &[PathBuf]) -> Vec<Project> {
    let mut found: BTreeMap<(PathBuf, usize), Vec<PathBuf>> = BTreeMap::new();
    for path in installed {
        let Some(ecosystem) = ecosystem_of(path, top) else {
            continue;
        };
        let governing = path.ancestors().skip(1).find_map(|dir| {
            let manager = MANAGERS.iter().position(|manager| {
                manager.ecosystem == ecosystem && index.find(&to_git(&dir.join(manager.lockfile))).is_some()
            })?;
            Some((dir.to_path_buf(), manager))
        });
        if let Some(key) = governing {
            found.entry(key).or_default().push(path.clone());
        }
    }
    let project = |((dir, manager), mut installed): ((PathBuf, usize), Vec<PathBuf>)| {
        if MANAGERS[manager].ecosystem == Ecosystem::Python {
            // Only one environment is used. Whoever makes it himself may give it another name.
            installed.sort_by_key(|path| !path.ends_with(".venv"));
            installed.truncate(1);
        }
        Project { dir, manager, installed }
    };
    found.into_iter().map(project).collect()
}

/// Manifests in which a branch may ask for other packages than the `main` checkout, where git tracks no lockfile, and what to
/// type to install them. `installed` are the directories with the packages of the main checkout.
pub fn unlocked(main: Checkout, branch: Checkout, installed: &[PathBuf]) -> BTreeMap<PathBuf, String> {
    let find = |path: &PathBuf| {
        let ecosystem = ecosystem_of(path, main.top)?;
        let name = match ecosystem {
            Ecosystem::JavaScript => "package.json",
            Ecosystem::Python => "pyproject.toml",
            Ecosystem::Ruby => "Gemfile",
            Ecosystem::Php => "composer.json",
            _ => return None,
        };
        let has_manifest = |dir: &&Path| branch.index.find(&to_git(&dir.join(name))).is_some();
        let dir = path.ancestors().skip(1).find(has_manifest)?;
        let needs = |checkout: Checkout| {
            let text = std::fs::read(checkout.top.join(dir).join(name)).unwrap_or_default();
            // Of a file in another format, everything counts.
            let manifest = serde_json::from_slice::<Value>(&text);
            manifest.map_or(text, |manifest| NEEDS.map(|part| manifest[part].to_string()).concat().into_bytes())
        };
        if !projects(branch.index, main.top, std::slice::from_ref(path)).is_empty() || needs(main) == needs(branch) {
            return None;
        }
        let has = |file: &str| main.top.join(dir).join(file).is_file();
        let is_used = |manager: &&Manager| {
            manager.ecosystem == ecosystem
                && !manager.program.is_empty()
                && (has(manager.lockfile) || has(manager.marker))
        };
        let command = match MANAGERS.iter().find(is_used).map(|manager| manager.program) {
            Some("uv") => "uv sync".to_owned(),
            Some(program) => format!("{program} install"),
            None if ecosystem == Ecosystem::Python => "pip install -e .".to_owned(),
            None => return None,
        };
        Some((dir.join(name), shell::line_in(dir, &command)))
    };
    installed.iter().filter_map(find).collect()
}

impl Project {
    fn manager(&self) -> &'static Manager {
        &MANAGERS[self.manager]
    }

    /// Whether a branch has all of the packages in git, with the record of their installation.
    pub fn is_committed(&self, index: &Index) -> bool {
        index.find(&to_git(&self.dir.join(self.manager().marker))).is_some()
    }

    /// Name for messages and for the state file.
    pub fn key(&self) -> String {
        String::from_utf8_lossy(&to_git(&self.dir.join(self.manager().lockfile))).into_owned()
    }

    /// The directory with the lockfile in a checkout, as it is shown.
    pub fn place(&self, top: &Path) -> PathBuf {
        // If nothing is added to a path, it gets a slash at its end.
        normalize(&top.join(&self.dir))
    }

    /// Whether the packages are in a virtual environment.
    fn is_python(&self) -> bool {
        self.manager().ecosystem == Ecosystem::Python
    }

    /// Identifies what should be installed in a checkout. `None` if the lockfile is not tracked there.
    pub fn fingerprint(&self, checkout: Checkout) -> Option<String> {
        let Inputs { settings, patches } = self.inputs(checkout)?;
        Some(hash_of(checkout.index, &[settings, patches].concat()))
    }

    /// Whether the packages that belong to the files of the `main` checkout are those that a branch wants.
    pub fn is_same(&self, main: Checkout, branch: Checkout) -> bool {
        let files = [main, branch].map(|checkout| self.origins(checkout, main.top));
        matches!(files, [Some(there), Some(here)] if are_same(main, &there, branch, &here))
    }

    /// The files that packages are made from: those that decide what has to be installed, and the directories of which the
    /// `main` checkout has copies.
    fn origins<'a>(&self, checkout: Checkout<'a>, main: &Path) -> Option<Vec<&'a Entry>> {
        let Inputs { settings, patches } = self.inputs(checkout)?;
        let mut files = [settings, patches].concat();
        for (dir, _) in self.copies(main) {
            files.extend(checkout.index.below(&to_git(&dir)));
        }
        Some(files)
    }

    /// Whether a checkout has the packages that belong to its files, as far as anybody can tell without the package manager.
    pub fn is_installed(&self, checkout: Checkout) -> bool {
        let is_current = |(dir, time): &(PathBuf, _)| are_older(checkout, checkout.index.below(&to_git(dir)), *time);
        self.is_locked(checkout.top)
            && self.has_applied_patches(checkout)
            && self.copies(checkout.top).iter().all(is_current)
    }

    fn has_applied_patches(&self, checkout: Checkout) -> bool {
        are_older(checkout, self.patches(checkout), self.last_installation(checkout.top))
    }

    /// Whether the packages are those of the lockfile.
    pub fn is_locked(&self, top: &Path) -> bool {
        let lockfile = top.join(&self.dir).join(self.manager().lockfile);
        time_of(&lockfile) <= self.last_installation(top) || self.is_recorded(top) == Some(true)
    }

    /// Whether the `main` checkout does not have all that was installed in another one with the same lockfile.
    pub fn is_incomplete(&self, main: &Path, top: &Path) -> bool {
        let names = |top: &Path| -> BTreeSet<String> {
            let packages = self.python_packages(top).into_iter().map(|package| package.name + " " + &package.version);
            packages.chain(self.entries(top).map(|item| item.name.to_string_lossy().into_owned())).collect()
        };
        self.is_recorded(main) == Some(false) || !names(top).is_subset(&names(main))
    }

    /// Python packages that an installation has left in the version of the `main` checkout, although the lockfile has another
    /// one: they belong to extras or groups that somebody has chosen there.
    pub fn left(&self, main: &Path, top: &Path) -> Vec<PathBuf> {
        let [there, here] = [main, top].map(|top| python::packages_in(&self.text_of_lockfile(top)));
        let packages = self.python_packages(top).into_iter().map(|package| (package.name, package.version));
        let left = &(&packages.collect::<BTreeSet<_>>() & &there) - &here;
        let has_another = |(name, _): &(String, String)| here.iter().any(|(other, _)| other == name);
        left.into_iter().filter(has_another).map(|(name, _)| name.into()).collect()
    }

    fn text_of(&self, top: &Path, name: &str) -> String {
        String::from_utf8_lossy(&std::fs::read(top.join(&self.dir).join(name)).unwrap_or_default()).into_owned()
    }

    fn text_of_lockfile(&self, top: &Path) -> String {
        self.text_of(top, self.manager().lockfile)
    }

    fn inputs<'a>(&self, Checkout { top, index }: Checkout<'a>) -> Option<Inputs<'a>> {
        let manager = self.manager();
        index.find(&to_git(&self.dir.join(manager.lockfile)))?;
        let text = self.text_of_lockfile(top);
        // patch-package knows from its name what a patch is for, and Bun writes the name into the lockfile. The others
        // write a hash of it there.
        let is_patching = manager.ecosystem == Ecosystem::JavaScript
            && [&text, &self.text_of(top, "package.json")].iter().any(|text| text.contains("patch-package"));
        let is_applied =
            |name: &str| is_patching && name.contains('+') || manager.program == "bun" && text.contains(name);
        // Lines such as `-e ./libs/tax[all]` name packages in the repository, which say themselves what they need.
        let paths = text.lines().filter_map(|line| line.trim_start_matches("-e ").split(['[', ' ', ';']).next());
        let paths = paths.filter(|path| path.starts_with('.')).map(|path| normalize(&self.dir.join(path)));
        let named: Vec<PathBuf> = paths.collect();
        let is_named = |path: PathBuf| path.parent().is_some_and(|dir| named.iter().any(|named| named == dir));

        let dir = to_git(&self.dir);
        let mut inputs = Inputs { settings: Vec::new(), patches: Vec::new() };
        for entry in index.below(&dir) {
            let path = index.path(entry);
            let inside = String::from_utf8_lossy(if dir.is_empty() { path } else { &path[dir.len() + 1..] });
            let name = inside.rsplit('/').next().unwrap_or(&inside);
            let is_setting = name == manager.lockfile || SETTINGS.contains(&name);
            // Scripts and entry points of Python projects are listed there and not in the lockfile.
            let is_manifest = self.is_python() && name == "pyproject.toml";
            let does_count = if manager.program.is_empty() {
                // They can name each other, for example `requirements/base.txt`.
                let is_list = name.ends_with(".txt") && (inside.starts_with("requirements") || text.contains(&*inside));
                is_list || inside == ".python-version" || (is_setting || is_manifest) && is_named(from_git(path))
            } else {
                name.len() == inside.len() && is_setting || is_manifest
            };
            if does_count {
                inputs.settings.push(entry);
            } else if name.ends_with(".patch") && is_applied(name) {
                inputs.patches.push(entry);
            }
        }
        Some(inputs)
    }

    fn patches<'a>(&self, checkout: Checkout<'a>) -> Vec<&'a Entry> {
        self.inputs(checkout).map(|inputs| inputs.patches).unwrap_or_default()
    }

    fn python_packages(&self, top: &Path) -> Vec<Package> {
        if self.is_python() { python::packages(&self.environment(top)) } else { Vec::new() }
    }

    /// The directories of a checkout that are installed as copies, and when that was done.
    pub fn copies(&self, top: &Path) -> Vec<(PathBuf, Option<i128>)> {
        let mark = match self.manager().program {
            "pnpm" => "directory: ",
            "yarn" | "bun" => "@file:",
            _ => {
                let packages = self.python_packages(top).into_iter();
                return packages.filter_map(|package| Some((package.copied_from(top)?, Some(package.time)))).collect();
            }
        };
        let (text, installed) = (self.text_of_lockfile(top), self.last_installation(top));
        let rest = text.match_indices(mark).map(|(at, _)| text[at + mark.len()..].trim_start_matches('\''));
        let paths = rest.filter_map(|rest| rest.split(['"', '\'', ',', '}', ':', '\n']).next());
        let dirs = paths.map(|path| normalize(&top.join(&self.dir).join(path)));
        dirs.filter_map(|dir| Some((dir.strip_prefix(top).ok()?.to_path_buf(), installed))).collect()
    }

    /// Whether an installation would keep packages in a copy of `main`'s that the branch wants to be others.
    pub fn starts_over(&self, main: Checkout, branch: Checkout) -> bool {
        if self.inputs(main).is_none() {
            // Perhaps another package manager has installed them. This one would leave what it does not know, or fail.
            return true;
        }
        if self.manager().program == "bun" {
            // It leaves packages that are not in the lockfile.
            return !self.is_same(main, branch);
        }
        // A package that is patched counts as installed, and the next patch does not fit it.
        let [there, here] = [main, branch].map(|checkout| self.patches(checkout));
        !are_same(main, &there, branch, &here) || !self.has_applied_patches(main)
    }

    /// Takes out of a copy of `main`'s packages what an installation would leave although the branch does not want it.
    ///
    /// For Python, these are packages that its lockfile does not have any more. What is in neither lockfile was installed on
    /// purpose, and only the main checkout knows which extras and groups somebody has chosen.
    pub fn take_out(&self, main: &Path, top: &Path) -> Result<()> {
        let modules = top.join(&self.dir).join("node_modules");
        match self.manager().program {
            // With this record, it does not look at what is in the copies of directories.
            "pnpm" => fsx::remove(&modules.join(".pnpm-workspace-state-v1.json")),
            // The same is true here, but without the rest of the record, it would run the scripts of all packages.
            "yarn" if !self.copies(top).is_empty() => {
                let path = modules.join(".yarn-integrity");
                let record = std::fs::read(&path).ok().and_then(|text| serde_json::from_slice(&text).ok());
                record.map_or(Ok(()), |mut record: Value| {
                    record["lockfileEntries"] = serde_json::json!({});
                    fsx::write_atomic(&path, record.to_string().as_bytes())
                })
            }
            _ if self.is_python() => {
                let names = |top: &Path| -> BTreeSet<String> {
                    python::packages_in(&self.text_of_lockfile(top)).into_iter().map(|(name, _)| name).collect()
                };
                let (there, here) = (names(main), names(top));
                let is_removed = |package: &Package| there.contains(&package.name) && !here.contains(&package.name);
                // An installer only looks at the version of a copy.
                let is_old = |package: &Package| here.contains(&package.name) && package.copied_from(top).is_some();
                let packages = self.python_packages(top).into_iter();
                let mut unfit = packages.filter(|package| is_removed(package) || is_old(package));
                unfit.try_for_each(|package| package.uninstall(&self.environment(top)))
            }
            _ => Ok(()),
        }
    }

    /// When something was installed for the last time.
    fn last_installation(&self, top: &Path) -> Option<i128> {
        if self.is_python() {
            return self.python_packages(top).iter().map(|package| package.time).max();
        }
        // The second one is that of the newer Yarn.
        let markers = [self.manager().marker, ".yarn/install-state.gz"].map(|marker| top.join(&self.dir).join(marker));
        let written = markers.iter().filter(|marker| marker.is_file()).filter_map(|marker| time_of(marker)).max();
        written.or_else(|| self.entries(top).map(|item| item.meta.mtime).max())
    }

    /// What is in the installed directories, without the caches that tools put there.
    fn entries(&self, top: &Path) -> impl Iterator<Item = fsx::Item> {
        let items = self.installed.iter().flat_map(move |path| fsx::list(&top.join(path)).unwrap_or_default());
        items.filter(|item| !item.name.as_encoded_bytes().starts_with(b"."))
    }

    /// Whether the package manager has noted that exactly this lockfile is installed. `None` if it notes nothing. Switching
    /// to another branch and back gives the lockfile a new time, but changes nothing.
    fn is_recorded(&self, top: &Path) -> Option<bool> {
        let read = |path: &str| std::fs::read(top.join(&self.dir).join(path)).ok();
        let manager = self.manager();
        let lockfile = read(manager.lockfile)?;
        match manager.program {
            "pnpm" => Some(read("node_modules/.pnpm/lock.yaml")? == lockfile),
            "npm" => Some(npm_has_installed(&lockfile, &read(manager.marker)?)),
            _ => None,
        }
    }

    /// Whether somebody has changed installed files after `since`, for example to debug a library.
    pub fn is_edited(&self, top: &Path, since: i128) -> bool {
        // Python writes compiled files next to its modules, which changes the times of directories. Whoever uninstalls a
        // package changes that of the directory with all packages, or with all clones of repositories.
        let names = !self.is_python();
        self.installed.iter().map(|path| top.join(path)).any(|path| {
            let mut places = python::places(&path).chain(policy::places_of_clones(&path));
            places.any(|place| time_of(&place) > Some(since)) || fsx::has_changed(&path, since, names, &is_volatile)
        })
    }

    /// Whether packages may be missing because something among them has come or gone after `since`. npm and Bun leave no other
    /// trace when they remove one, and neither do tools when they make a cache there.
    pub fn may_be_incomplete(&self, top: &Path, since: i128) -> bool {
        !self.is_python() && self.installed.iter().any(|path| time_of(&top.join(path)) > Some(since))
    }

    /// Whether a checkout has the same files as the `main` checkout, and all packages that were installed there for them.
    pub fn is_complete(&self, main: Checkout, here: Checkout) -> bool {
        let has_all = |path: &PathBuf| {
            let is_there = |item: &fsx::Item| fsx::exists(&here.top.join(path).join(&item.name));
            let items = fsx::list(&main.top.join(path));
            items.is_ok_and(|items| items.iter().all(|item| is_volatile(&item.name) || is_there(item)))
        };
        self.is_same(main, here) && self.is_installed(main) && self.installed.iter().all(has_all)
    }

    /// What to type to install the packages.
    pub fn command_line(&self) -> String {
        let manager = self.manager();
        [&[manager.program], manager.arguments].concat().join(" ")
    }

    /// The command that installs the packages of a checkout. `are_ours` if nobody could change them yet.
    pub fn command(&self, top: &Path, are_ours: bool) -> Result<Command> {
        let manager = self.manager();
        let program = find_program(manager.program)
            .with_context(|| format!("{} needs {}, which is not installed", self.key(), manager.program))?;
        let mut command = Command::new(program);
        command.args(manager.arguments);
        match manager.program {
            // The two generations of Yarn have different words for the same thing.
            "yarn" if self.is_for_older_yarn(top) => drop(command.arg("--frozen-lockfile")),
            "yarn" => drop(command.arg("--immutable")),
            // It asks before it replaces what another version or other settings have made, and nobody can answer. Without an
            // answer, the older ones change nothing and call that a success. A variable has no effect.
            "pnpm" => drop(command.arg("--config.confirmModulesPurge=false")),
            "bun" if cfg!(not(target_os = "macos")) => drop(command.arg("--backend=copyfile")),
            // Its cache does not notice every change of a directory.
            "uv" if are_ours => {
                let copies = python::copies_in(&self.text_of_lockfile(top));
                command.args(copies.iter().flat_map(|name| ["--reinstall-package", name]));
            }
            _ => {}
        }
        Ok(command)
    }

    /// Whether the packages of a checkout are installed by the first generation of Yarn.
    fn is_for_older_yarn(&self, top: &Path) -> bool {
        self.manager().program == "yarn" && !fsx::exists(&top.join(&self.dir).join(".yarnrc.yml"))
    }

    /// What to type to run the [`command`](Self::command).
    pub fn line(&self, command: &Command) -> String {
        let words = [OsStr::new(self.manager().program)].into_iter().chain(command.get_args());
        words.map(|word| quoted(&word.to_string_lossy())).collect::<Vec<_>>().join(" ")
    }

    /// The directory in which Python packages are installed.
    fn environment(&self, top: &Path) -> PathBuf {
        top.join(self.installed.first().unwrap_or(&self.dir))
    }

    /// Runs the [`command`](Self::command), and with it the scripts of packages. `adapt` prepares it for work in the
    /// checkout.
    pub fn install(&self, top: &Path, mut command: Command, adapt: impl Fn(&mut Command)) -> Result<()> {
        let dir = self.place(top);
        adapt(command.current_dir(&dir));
        for name in MISLEADING {
            command.env_remove(name);
        }
        if self.manager().program == "pnpm" {
            // By default it links files to its store, so that an edit here would appear in every project.
            let names = ["npm_config_package_import_method", "pnpm_config_package_import_method"];
            command.envs(names.map(|name| (name, "clone-or-copy")));
        }
        if cfg!(not(target_os = "macos")) {
            command.env("UV_LINK_MODE", "copy");
        }
        // Two of the older Yarn destroy each other's files in the cache that they share. With its own option against that, it
        // never ends in a sandbox where it cannot listen on a port.
        let take_turn = || Lock::take(&ports::home()?.join("yarn-cache.lock"));
        let _turn = self.is_for_older_yarn(top).then(take_turn).transpose()?;
        let line = self.line(&command);
        let (is_done, text) = shell::outcome(&mut command).with_context(|| format!("cannot run {line}"))?;
        // The output is of interest only if it fails.
        ensure!(is_done, "{line} failed in {}\n{}", dir.display(), shell::last_lines(&text, 20));
        Ok(())
    }

    /// Makes the record of npm newer than the directories that were copied with it. If npm distrusts it, a package counts as
    /// installed as soon as its version is right, and a git dependency would keep the commit of the main checkout.
    pub fn refresh_marker(&self, top: &Path) {
        if self.manager().program == "npm" {
            let _ = fsx::touch(&top.join(&self.dir).join(self.manager().marker));
        }
    }
}

/// Compares a lockfile of npm with the record that it keeps in `node_modules`.
fn npm_has_installed(lockfile: &[u8], record: &[u8]) -> bool {
    let read = |text| serde_json::from_slice::<Value>(text).ok();
    let (Some(lockfile), Some(record)) = (read(lockfile), read(record)) else {
        return false;
    };
    let (Some(wanted), Some(present)) = (lockfile["packages"].as_object(), record["packages"].as_object()) else {
        return false;
    };
    let is_same =
        |a: &Value, b: &Value| ["version", "resolved", "integrity", "link"].iter().all(|key| a[key] == b[key]);
    // Packages for other systems are not installed. The project itself has no name here.
    let may_be_missing = |path: &str, package: &Value| path.is_empty() || package["optional"] == true;
    present.iter().all(|(path, package)| wanted.get(path).is_some_and(|other| is_same(package, other)))
        && wanted.iter().all(|(path, package)| present.contains_key(path) || may_be_missing(path, package))
}

/// When a file or directory was changed.
fn time_of(path: &Path) -> Option<i128> {
    fsx::meta(path).ok().map(|meta| meta.mtime)
}

/// Whether files of a checkout were changed before something was installed there.
fn are_older<'a>(checkout: Checkout, entries: impl IntoIterator<Item = &'a Entry>, installed: Option<i128>) -> bool {
    let Checkout { top, index } = checkout;
    entries.into_iter().all(|entry| time_of(&top.join(from_git(index.path(entry)))) <= installed)
}

/// Whether files of the `main` checkout and of a branch are the same. If one of them is modified there, nobody knows.
fn are_same(main: Checkout, there: &[&Entry], branch: Checkout, here: &[&Entry]) -> bool {
    there.iter().all(|entry| main.index.is_clean(entry, main.top))
        && hash_of(main.index, there) == hash_of(branch.index, here)
}

/// Identifies files and what is in them.
fn hash_of(index: &Index, entries: &[&Entry]) -> String {
    let mut hash = sha1::Sha1::new();
    for entry in entries {
        hash.update(index.path(entry));
        hash.update([0]);
        hash.update(index.oid(entry));
    }
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Finds a program the way a shell does.
pub fn find_program(name: &str) -> Option<PathBuf> {
    program_among(std::env::split_paths(&std::env::var_os("PATH")?), name)
}

/// The file that a command runs. It is found as on Unix, in the directory and with the variables that the command gets.
/// Windows itself would look for it with ours. If there is none, the path leads nowhere.
pub fn program_of(command: &Command) -> PathBuf {
    let program = Path::new(command.get_program());
    let dir = command.get_current_dir().unwrap_or(Path::new(""));
    let changed = command.get_envs().find(|(name, _)| name.eq_ignore_ascii_case("PATH"));
    let path = changed.map_or_else(|| std::env::var_os("PATH"), |(_, value)| value.map(OsStr::to_owned));
    let dirs: Vec<PathBuf> = if program.components().count() == 1 {
        let places = std::env::split_paths(path.as_deref().unwrap_or_default());
        // A semicolon at the end of the variable does not mean the directory of the command.
        places.filter(|place| !place.as_os_str().is_empty()).map(|place| dir.join(place)).collect()
    } else {
        vec![dir.to_path_buf()]
    };
    let found = program.to_str().and_then(|name| program_among(dirs.into_iter(), name));
    found.unwrap_or_else(|| dir.join(program))
}

/// Finds a program in the first of some directories that has it. On Windows, package managers are scripts, which
/// the system only starts by their full name. What has no ending there is meant for another shell.
pub fn program_among(dirs: impl Iterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    let endings: &[&str] = match () {
        () if cfg!(unix) => &[""],
        () if name.contains('.') => &[".exe", ".cmd", ".bat", ""],
        () => &[".exe", ".cmd", ".bat"],
    };
    // Programs from the store of Microsoft are entries that lead to no file and can only be started.
    let is_from_store = |path: &Path| cfg!(windows) && fsx::meta(path).is_ok_and(|meta| meta.kind == fsx::Kind::File);
    dirs.flat_map(|dir| endings.iter().map(move |ending| dir.join(format!("{name}{ending}"))))
        .find(|path| path.is_file() || is_from_store(path))
}

/// Names of entries in installed packages that change through normal use.
fn is_volatile(name: &OsStr) -> bool {
    let known = [
        ".bin.lock",
        ".cache",
        ".modules.yaml",
        ".package-lock.json",
        ".pnpm-workspace-state-v1.json",
        ".tmp",
        ".vite",
        ".vite-temp",
        ".vitest",
        "__pycache__",
    ];
    known.iter().any(|known| name == *known) || Path::new(name).extension().is_some_and(|extension| extension == "pyc")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Repo;
    use crate::git::testing::{commit, repo, write};

    fn index_of(top: &Path) -> Index {
        Repo::find(top).unwrap().index_of(top).unwrap()
    }

    #[test]
    fn projects_finds_the_lockfile_that_governs_a_nested_directory() {
        let dir = repo(&[("pnpm-lock.yaml", ""), ("packages/a/package.json", ""), ("docs/package-lock.json", "")]);
        let installed = ["node_modules", "packages/a/node_modules", "docs/node_modules"].map(PathBuf::from);
        let found = projects(&index_of(dir.path()), dir.path(), &installed);
        let found: Vec<_> = found.iter().map(|project| (project.key(), project.installed.len())).collect();
        assert_eq!(found, [("pnpm-lock.yaml".to_owned(), 2), ("docs/package-lock.json".to_owned(), 1)]);
    }

    #[test]
    fn projects_have_one_environment_for_python() {
        let dir = repo(&[("uv.lock", "")]);
        write(dir.path(), &[(".tox/py/pyvenv.cfg", ""), (".venv/pyvenv.cfg", ""), ("env/pyvenv.cfg", "")]);
        for (installed, used) in [([".tox/py", ".venv"], ".venv"), ([".tox/py", "env"], ".tox/py")] {
            let found = projects(&index_of(dir.path()), dir.path(), &installed.map(PathBuf::from));
            assert_eq!(found[0].installed, [Path::new(used)]);
        }
    }

    #[test]
    fn projects_leaves_out_directories_without_a_lockfile() {
        let dir = repo(&[("package.json", "")]);
        assert_eq!(projects(&index_of(dir.path()), dir.path(), &["node_modules".into()]), []);
    }

    /// A project in the directory `app` with this lockfile, some more tracked files and what is installed there.
    fn app(lockfile: &str, text: &str, tracked: &[&str], installed: &[(&str, &str)]) -> (tempfile::TempDir, Project) {
        let tracked = tracked.iter().map(|path| (*path, "1")).chain([(lockfile, text), ("app/.npmrc", "1")]);
        let dir = repo(&tracked.collect::<Vec<_>>());
        write(dir.path(), &[("app/node_modules/a", ""), ("app/.venv/pyvenv.cfg", "")]);
        write(dir.path(), installed);
        let found = ["app/node_modules", "app/.venv"].map(PathBuf::from);
        let project = projects(&index_of(dir.path()), dir.path(), &found).remove(0);
        (dir, project)
    }

    /// Whether the fingerprint of such a project is another one after a file was changed.
    fn follows(lockfile: &str, text: &str, changed: &str) -> bool {
        let (dir, project) = app(lockfile, text, &[changed], &[]);
        let fingerprint = || {
            let index = index_of(dir.path());
            project.fingerprint(Checkout { top: dir.path(), index: &index })
        };
        let before = fingerprint();
        write(dir.path(), &[(changed, "2")]);
        commit(dir.path(), "second");
        before != fingerprint()
    }

    #[test]
    fn the_fingerprint_follows_the_lockfile_and_settings_but_not_sources() {
        for (file, expected) in [("app/package-lock.json", true), ("app/.npmrc", true), ("app/src/a.js", false)] {
            assert_eq!(follows("app/package-lock.json", "", file), expected, "{file}");
        }
    }

    #[test]
    fn the_fingerprint_follows_patches_only_if_something_applies_them() {
        let with_script = r#"{"packages": {"node_modules/patch-package": {}}}"#;
        assert!(follows("app/package-lock.json", with_script, "app/patches/x+1.0.0.patch"));
        assert!(!follows("app/package-lock.json", with_script, "app/docs/x.patch"));
        assert!(!follows("app/package-lock.json", "{}", "app/patches/x+1.0.0.patch"));
        assert!(follows(
            "app/bun.lock",
            r#"{"patchedDependencies": {"x@1.0.0": "patches/x.patch"}}"#,
            "app/patches/x.patch"
        ));
    }

    #[test]
    fn the_program_that_applies_patches_may_be_in_a_script_only() {
        let (dir, project) = app("app/package-lock.json", "{}", &["app/patches/x+1.0.0.patch"], &[]);
        write(dir.path(), &[("app/package.json", r#"{"scripts": {"postinstall": "npx patch-package"}}"#)]);
        let index = index_of(dir.path());
        assert_eq!(project.patches(Checkout { top: dir.path(), index: &index }).len(), 1);
    }

    #[test]
    fn only_requirements_decide_what_belongs_to_requirements_txt() {
        let text = "-r requirements/base.txt\n-c versions.txt\n-e .[dev]\n./libs/tax\n";
        for (file, expected) in [
            ("app/requirements/base.txt", true),
            ("app/versions.txt", true),
            ("app/.python-version", true),
            ("app/pyproject.toml", true),
            ("app/libs/tax/setup.py", true),
            ("app/libs/mail/setup.py", false),
            ("app/notes.txt", false),
            ("app/jobs/requirements.txt", false),
        ] {
            assert_eq!(follows("app/requirements.txt", text, file), expected, "{file}");
        }
        assert!(!follows("app/requirements.txt", "six\n", "app/pyproject.toml"));
    }

    /// Bun has no record of its own.
    #[test]
    fn packages_older_than_the_lockfile_or_a_patch_are_not_current() {
        let text = r#"{"packages": {"node_modules/patch-package": {}}}"#;
        let patch = "app/patches/x+1.0.0.patch";
        for (lockfile, newest) in [
            ("app/package-lock.json", "app/node_modules/.package-lock.json"),
            ("app/yarn.lock", "app/.yarn/install-state.gz"),
            ("app/bun.lock", "app/node_modules/b"),
        ] {
            let (dir, project) = app(lockfile, text, &[patch], &[(newest, ""), ("app/node_modules/.vite/a.js", "")]);
            let set_time = |path, time| fsx::set_mtime(&dir.path().join(path), time).unwrap();
            let is_installed = || {
                let index = index_of(dir.path());
                project.is_installed(Checkout { top: dir.path(), index: &index })
            };
            let now = time_of(&dir.path().join(newest)).unwrap();
            // The caches of tools that somebody uses do not make packages newer.
            set_time("app/node_modules/.vite", now + 2_000_000_000);
            for path in [lockfile, patch] {
                set_time(path, now);
                assert!(is_installed(), "{path}");
                set_time(path, now + 1_000_000_000);
                assert!(!is_installed(), "{path}");
                set_time(path, now);
            }
        }
    }

    #[test]
    fn npm_may_leave_out_packages_for_other_systems() {
        let lockfile =
            br#"{"packages": {"": {}, "node_modules/a": {"version": "1"}, "node_modules/b": {"optional": true}}}"#;
        assert!(npm_has_installed(lockfile, br#"{"packages": {"node_modules/a": {"version": "1", "dev": true}}}"#));
        assert!(!npm_has_installed(lockfile, br#"{"packages": {"node_modules/a": {"version": "2"}}}"#));
        assert!(!npm_has_installed(lockfile, br#"{"packages": {}}"#));
    }

    #[test]
    fn nobody_knows_which_packages_are_beside_a_modified_lockfile() {
        let (dir, project) = app("app/package-lock.json", "1", &[], &[]);
        let index = index_of(dir.path());
        let checkout = Checkout { top: dir.path(), index: &index };
        assert!(project.is_same(checkout, checkout));
        write(dir.path(), &[("app/package-lock.json", "22")]);
        assert!(!project.is_same(checkout, checkout));
    }
}
