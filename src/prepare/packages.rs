//! Brings installed packages in line with the lockfiles of a branch.
//!
//! Whatever only we could change until now can be deleted or replaced. In packages that somebody may have worked with, we only
//! do what he would do as well: we run the command that installs them.

use super::{Job, Model, Paths, Report, Site, is_tracked};
use crate::deps::{self, Checkout, Project};
use crate::env::{self, DIRENV};
use crate::fsx::{self, Kind};
use crate::git::to_git;
use crate::index::{Entry, Index};
use crate::path::{canonical, file_name, from_git, leads_into, normalize};
use crate::policy::{self, Class, class_of};
use crate::python;
use crate::relocate;
use crate::shell::line_in;
use crate::state::Slot;
use crate::trace::step;
use anyhow::Result;
use serde_json::{Deserializer, Value};
use sha2::Digest;
use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Packages that are not those that the branch wants.
pub(super) struct Unfit {
    project: Project,
    /// Fingerprint of what the branch wants.
    wanted: String,
    /// Whether nobody could change them yet.
    are_ours: bool,
    /// Whether they are a copy from a main checkout that is itself older than its lockfile.
    is_outdated: bool,
}

impl Site<'_> {
    /// Forgets what is recorded about packages that somebody has changed by hand, because package managers
    /// do not notice that, or in which some may be missing. The next branch gets others.
    pub fn forget_edited_packages(&self, slot: &mut Slot, index: &Index, ignored: &[PathBuf]) {
        let is_installed = |path: &&PathBuf| class_of(&slot.path.join(path)) == Class::Dependencies;
        let installed: Vec<PathBuf> = ignored.iter().filter(is_installed).cloned().collect();
        let here = Checkout { top: &slot.path, index };
        let main = LazyCell::new(|| self.repo.index_of(&self.repo.main).ok());
        let projects = deps::projects(index, here.top, &installed);
        // Where the branch has got another lockfile, another package manager may have replaced them.
        slot.packages.retain(|key, _| projects.iter().any(|project| project.key() == *key));
        for project in projects {
            let (key, since) = (project.key(), slot.finished.into());
            let is_complete = || {
                let main = main.as_ref().map(|index| Checkout { top: &self.repo.main, index });
                // Somebody may have installed the packages of another lockfile in the meantime.
                project.fingerprint(here).as_ref() == slot.packages.get(&key)
                    && main.is_some_and(|main| project.is_complete(main, here))
            };
            if project.is_edited(here.top, since) || project.may_be_incomplete(here.top, since) && !is_complete() {
                slot.packages.remove(&key);
            }
        }
    }
}

impl Job<'_> {
    /// Directories of installed packages in the main checkout.
    fn installed_in_main(&self, model: &Model) -> Vec<PathBuf> {
        let is_installed = |path: &PathBuf| class_of(&self.main().join(path)) == Class::Dependencies;
        // Git may have all packages, but not what a tool or the Finder has left next to them.
        let ignored = model.ignored.iter().filter(|path| !is_hidden(path) || is_installed(path));
        policy::with_whole_packages(self.main(), ignored).into_iter().filter(is_installed).collect()
    }

    /// Whether packages of the main checkout are copied. What a link leads to belongs to somebody else.
    fn is_copied(&self, path: &Path) -> bool {
        let place = self.main().join(path);
        fsx::meta(&place).is_ok_and(|meta| meta.kind != Kind::Link) && !self.how.leaves_out(&place)
    }

    /// The projects of a branch whose packages come from the main checkout, where they are `installed`.
    fn projects(&self, installed: &[PathBuf], index: &Index) -> Vec<Project> {
        let mut projects = deps::projects(index, self.main(), installed);
        projects.retain_mut(|project| {
            // An installation writes into all of them, and through links as well.
            let are_here = project.installed.iter().all(|path| leads_into(&self.top, &self.top.join(path)));
            project.installed.retain(|path| self.is_copied(path));
            are_here && !project.installed.is_empty() && !project.is_committed(index)
        });
        projects
    }

    /// Throws away packages in a checkout that another branch has used, unless they are recorded as those that this branch
    /// wants. It gets those of the main checkout instead. `present` are the ignored files.
    pub(super) fn drop_packages(&self, slot: &Slot, index: &Index, present: &mut Vec<PathBuf>) -> Result<()> {
        let is_installed = |path: &&PathBuf| class_of(&self.top.join(path)) == Class::Dependencies;
        let mut wrong: Vec<PathBuf> = present.iter().filter(is_installed).cloned().collect();
        for project in deps::projects(index, &self.top, &wrong) {
            let wanted = project.fingerprint(Checkout { top: &self.top, index });
            // Nobody has written down what was in a directory when it was copied, or when something was compiled from it.
            let has_modules = |path| !python::modules_from(&self.top, &self.top.join(path), true).is_empty();
            let is_unknown = !project.copies(&self.top).is_empty() || project.installed.iter().any(has_modules);
            if wanted.as_ref() == slot.packages.get(&project.key()) && !is_unknown {
                wrong.retain(|path| !project.installed.contains(path));
            }
        }
        present.retain(|path| !wrong.contains(path));
        wrong.iter().try_for_each(|path| self.drop_untracked(index, path))
    }

    /// Records which packages are those that the branch wants, and returns the others. `arrived` was copied just before. As
    /// long as nobody could use these copies, what an installation would leave in them can go.
    pub(super) fn judge_packages(
        &self,
        slot: &mut Slot,
        model: &Model,
        index: &Index,
        arrived: &Paths,
        report: &mut Report,
    ) -> Result<Vec<Unfit>> {
        let main = model.index.as_ref().map(|index| Checkout { top: self.main(), index });
        let branch = Checkout { top: &self.top, index };
        let recorded = std::mem::take(&mut slot.packages);
        // If the branch has files among them, git names the others one by one.
        let has_arrived = |path: &PathBuf| arrived.has(path) || arrived.0.iter().any(|one| one.starts_with(path));
        let mut unfit = Vec::new();
        let mut installed = self.installed_in_main(model);
        for project in self.projects(&installed, index) {
            let Some(wanted) = project.fingerprint(branch) else { continue };
            let is_missing = |path: &PathBuf| !fsx::exists(&self.top.join(path));
            let have_arrived = project.installed.iter().any(has_arrived);
            let are_ours = project.installed.iter().all(|path| has_arrived(path) || is_missing(path));
            let is_same = main.is_some_and(|main| project.is_same(main, branch));
            let key = project.key();
            let is_right = match recorded.get(&key) {
                // Only a command can remove a doubt about the packages of the main checkout.
                _ if is_same && project.command_line().is_empty() => true,
                _ if project.installed.iter().any(is_missing) => false,
                _ if have_arrived => are_ours && is_same && main.is_some_and(|main| project.is_installed(main)),
                // They were not installed yet, or we were interrupted.
                Some(recorded) if recorded.is_empty() => false,
                Some(recorded) if *recorded == wanted => true,
                _ => project.is_installed(branch),
            };
            if have_arrived {
                project.refresh_marker(&self.top);
                project.installed.iter().for_each(|path| self.register_links(path));
            }
            if is_right {
                self.record_packages(slot, &project, wanted);
                continue;
            }
            let command = project.command_line();
            if !command.is_empty() && project.installed.iter().any(|path| tracks_packages(index, path)) {
                // The package manager would replace files of the branch.
                report.notes.push(format!(
                    "packages of {key} may be missing, because git tracks some of them; to install them: {}",
                    line_in(&project.dir, &command)
                ));
                continue;
            }
            if are_ours {
                if main.is_none_or(|main| project.starts_over(main, branch)) {
                    let mut modules = project.installed.iter().filter(|path| path.ends_with("node_modules"));
                    modules.try_for_each(|path| self.drop_untracked(index, path))?;
                }
                project.take_out(self.main(), &self.top)?;
            }
            slot.packages.insert(key, String::new());
            let is_outdated = have_arrived && is_same && !project.is_locked(self.main());
            unfit.push(Unfit { project, wanted, are_ours, is_outdated });
        }
        // A command of the project may install them.
        if let Some(main) = main.filter(|_| self.config().setup.0.is_empty()) {
            installed.retain(has_arrived);
            report.notes.extend(deps::unlocked(main, branch, &installed).into_iter().map(|(manifest, command)| {
                format!(
                    "packages may be missing, because {} is not the same as in the main checkout and git tracks no \
                     lockfile; to install them: {command}",
                    manifest.display()
                )
            }));
        }
        Ok(unfit)
    }

    fn record_packages(&self, slot: &mut Slot, project: &Project, fingerprint: String) {
        // Without a record, the next branch gets them again.
        if self.missed(&Paths::new(&project.installed)).is_empty() {
            slot.packages.insert(project.key(), fingerprint);
        } else {
            slot.packages.remove(&project.key());
        }
    }

    /// Installs the packages that the branch wants to be others. See [`Self::judge_packages`].
    pub(super) fn install_packages(
        &self,
        slot: &mut Slot,
        model: &Model,
        index: &Index,
        unfit: Vec<Unfit>,
        report: &mut Report,
    ) {
        let packages = Paths::new(unfit.iter().flat_map(|unfit| &unfit.project.installed));
        for Unfit { project, wanted, are_ours, is_outdated } in unfit {
            match self.install(&project, slot, are_ours, report) {
                Ok(true) => {
                    if is_outdated && project.is_incomplete(self.main(), &self.top) {
                        report.notes.push(format!(
                            "packages were installed instead of copied, because the main checkout does not have what its \
                             {} asks for; to fix that: {}",
                            project.key(),
                            line_in(&project.place(self.main()), &project.command_line())
                        ));
                    }
                    let what = format!(
                        "{} does not install the extras and groups of the main checkout, so these packages keep its versions",
                        project.command_line()
                    );
                    report.note_files(&what, &project.left(self.main(), &self.top));
                    self.record_packages(slot, &project, wanted);
                }
                Ok(false) => {}
                Err(error) => report.problems.push(format!("{error:#}")),
            }
        }
        self.share_again(&packages, report);
        let mut installed = self.installed_in_main(model);
        installed.retain(|path| self.is_copied(path));
        if installed.iter().any(|path| relocate::lacks_build(&self.top.join(path), &self.top)) {
            let command = "pip install --no-build-isolation -e .";
            report.notes.push(format!("the compiled package cannot be imported before you run {command}"));
        }
        let has_layout = |top: &Path| fsx::children(&top.join(".direnv")).iter().any(|dir| policy::is_venv(dir));
        // Such as `layout python3` or `layout pyenv 3.15`. With other settings, one there is left from earlier.
        let asks_for_layout = |line: &str| line.split('#').next().is_some_and(|code| code.contains("layout py"));
        let settings = env::read(&self.top.join(DIRENV)).unwrap_or_default();
        if settings.lines().any(asks_for_layout) && has_layout(self.main()) && !has_layout(&self.top) {
            report.notes.push("direnv makes an empty Python environment here, so install the packages in it".into());
        }
        let lacks = |path: &&PathBuf| self.is_bound(path) && !fsx::exists(&self.top.join(path));
        let missing: Vec<PathBuf> = installed.iter().filter(lacks).cloned().collect();
        report.note_files("not copied, because it only works where it was installed; install it here", &missing);
        self.generate_clients(slot, index, report);
    }

    /// Runs the command that installs packages. Returns false if somebody else has to do it.
    fn install(&self, project: &Project, slot: &Slot, are_ours: bool, report: &mut Report) -> Result<bool> {
        let key = project.key();
        if project.command_line().is_empty() {
            report.notes.push(format!(
                "this branch has other requirements than the main checkout, so install the packages of {key} yourself"
            ));
            return Ok(false);
        }
        let command = project.command(&self.top, are_ours)?;
        let what = format!("the packages of {key} are not installed");
        if !self.may_run(&what, &project.dir, &project.line(&command), report) {
            return Ok(false);
        }
        let adapt = |command: &mut Command| self.adapt(command, slot);
        self.has_databases.wait();
        step("install packages", || project.install(&self.top, command, adapt))?;
        Ok(true)
    }

    /// Tells pnpm that a copied `node_modules` exists.
    ///
    /// With its global virtual store, there are only links in it, to packages that all projects on the machine
    /// share. `pnpm store prune` deletes those that no project uses which pnpm knows of.
    fn register_links(&self, modules: &Path) {
        let modules = self.top.join(modules);
        let state = std::fs::read(modules.join(".modules.yaml")).unwrap_or_default();
        let state: Value = serde_json::from_slice(&state).unwrap_or_default();
        let (Some(store), Some(packages)) = (state["storeDir"].as_str(), state["virtualStoreDir"].as_str()) else {
            return;
        };
        let Some(project) = modules.parent() else { return };
        if normalize(&modules.join(packages)).starts_with(&self.top) {
            return;
        }
        // The same name that pnpm would give it.
        let hash = sha2::Sha256::digest(project.to_string_lossy().as_bytes());
        let name: String = hash.iter().take(16).map(|byte| format!("{byte:02x}")).collect();
        let known = Path::new(store).join("projects");
        // Best effort: every installation does it as well.
        let _ = std::fs::create_dir_all(&known).and_then(|()| fsx::make_dir_link(project, &known.join(name)));
    }

    /// Generates Prisma clients that were made from other schemas than those of the branch. They are among the packages, or
    /// among other files that come from the main checkout, and no lockfile says from which schema they were made.
    fn generate_clients(&self, slot: &Slot, index: &Index, report: &mut Report) {
        for (dir, files) in prisma_schemas(index, &self.top) {
            let clients = clients_of(&files);
            // Whoever has committed a client decides when it is generated.
            let is_committed =
                |client: &PathBuf| client.strip_prefix(&self.top).is_ok_and(|path| is_tracked(index, path));
            if clients.is_empty() || clients.iter().any(is_committed) || are_made_from(&clients, &files) {
                continue;
            }
            let Some(program) = generator(&self.top, &dir) else { continue };
            if let Some(shared) = clients.iter().find(|client| !leads_into(&self.top, client)) {
                report.notes.push(format!(
                    "the Prisma client may not fit this branch, because other checkouts use it as well: {}; to change \
                     that, set output in the generator of the schema",
                    shared.display()
                ));
                continue;
            }
            let shown = format!("npx {} generate", program.file_stem().unwrap_or_default().display());
            if !self.may_run("the Prisma client was not generated", &dir, &shown, report) {
                continue;
            }
            let mut command = Command::new(program);
            let place = normalize(&self.top.join(&dir));
            command.arg("generate").current_dir(&place);
            self.adapt(&mut command, slot);
            match step("prisma generate", || crate::shell::outcome(&mut command)) {
                Ok((true, _)) => {}
                Ok((false, text)) => {
                    let text = crate::shell::last_lines(&text, 10);
                    report.problems.push(format!("prisma generate failed in {}\n{text}", place.display()));
                }
                Err(error) => report.problems.push(format!("cannot run prisma generate: {error:#}")),
            }
        }
    }
}

/// Whether something in a directory of packages is none, such as `.gitkeep` or `.cache`.
fn is_hidden(path: &Path) -> bool {
    file_name(path).starts_with('.')
}

/// Whether git has packages in a directory.
fn tracks_packages(index: &Index, dir: &Path) -> bool {
    let is_package = |entry: &Entry| {
        let path = from_git(index.path(entry));
        path.parent() != Some(dir) || !is_hidden(&path)
    };
    index.has(&to_git(dir)) || index.below(&to_git(dir)).any(is_package)
}

/// The program that generates a client for the package `dir`.
///
/// Since version 8, there is no such client: what Prisma makes from a schema is committed. Projects that still have
/// one use version 7 under a name of its own.
fn generator(top: &Path, dir: &Path) -> Option<PathBuf> {
    let program = |modules: &Path, name| deps::program_among([modules.join(".bin")].into_iter(), name);
    let major = |modules: &Path| -> Option<u32> {
        let manifest: Value = serde_json::from_slice(&std::fs::read(modules.join("prisma/package.json")).ok()?).ok()?;
        manifest["version"].as_str()?.split('.').next()?.parse().ok()
    };
    dir.ancestors().map(|dir| top.join(dir).join("node_modules")).find_map(|modules| {
        if let Some(program) = program(&modules, "prisma7") {
            return Some(Some(program));
        }
        let program = program(&modules, "prisma")?;
        Some(major(&modules).is_none_or(|major| major < 8).then_some(program))
    })?
}

/// Absolute paths of the Prisma schemas of all packages, except for packages in which one is modified.
fn prisma_schemas(index: &Index, top: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let place = |entry: &&Entry| top.join(from_git(index.path(entry)));
    let is_schema = |entry: &&Entry| index.path(entry).ends_with(b".prisma");
    let mut schemas: Vec<&Entry> = index.entries().iter().filter(is_schema).collect();
    // A client that somebody has committed looks like a package with the same schema.
    let clients = clients_of(&schemas.iter().map(place).collect::<Vec<_>>());
    schemas.retain(|entry| !clients.iter().any(|client| place(entry).starts_with(client)));

    let mut found: BTreeMap<PathBuf, Vec<&Entry>> = BTreeMap::new();
    for entry in schemas {
        let path = from_git(index.path(entry));
        let is_package = |dir: &&Path| index.find(&to_git(&dir.join("package.json"))).is_some();
        if let Some(package) = path.ancestors().skip(1).find(is_package) {
            found.entry(package.to_path_buf()).or_default().push(entry);
        }
    }
    found.retain(|_, entries| entries.iter().all(|entry| index.is_clean(entry, top)));
    found.into_iter().map(|(dir, entries)| (dir, entries.iter().map(place).collect())).collect()
}

/// The directories into which Prisma writes the clients for some schemas.
fn clients_of(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for file in files {
        let (Some(dir), Ok(text)) = (file.parent(), std::fs::read_to_string(file)) else { continue };
        for generator in text.split("generator ").skip(1).filter_map(|rest| rest.split('}').next()) {
            let setting = |name: &str| {
                let mut lines = generator.lines().filter_map(|line| line.trim().strip_prefix(name));
                lines.find_map(|rest| {
                    rest.trim_start().strip_prefix('=')?.trim_start().strip_prefix('"')?.split('"').next()
                })
            };
            if setting("provider").is_some_and(|name| ["prisma-client", "prisma-client-js"].contains(&name)) {
                let own = setting("output").map(|output| normalize(&dir.join(output)));
                found.extend(own.or_else(|| usual_client(dir)));
            }
        }
    }
    found
}

/// Whether clients were made from exactly these schemas. Prisma writes all files of a schema into its client as one text, in
/// which only the spaces are others.
fn are_made_from(clients: &[PathBuf], files: &[PathBuf]) -> bool {
    let dense = |text: String| text.split_whitespace().collect::<String>();
    let files: Vec<String> = files.iter().filter_map(|file| std::fs::read_to_string(file).ok()).map(dense).collect();
    let texts: Vec<String> = clients.iter().filter_map(|client| schema_in(client)).map(dense).collect();
    let known = |text: &String| files.iter().filter(|file| text.contains(*file)).map(String::len).sum::<usize>();
    texts.len() == clients.len()
        && texts.iter().all(|text| known(text) == text.len())
        && files.iter().all(|file| texts.iter().any(|text| text.contains(file)))
}

/// The schema that a client was made from. Each of the two generators has its own place for it.
fn schema_in(client: &Path) -> Option<String> {
    let read = |name: &str| std::fs::read_to_string(client.join(name)).ok();
    read("schema.prisma").or_else(|| {
        let code = read("internal/class.ts")?;
        let (_, text) = code.split_once("\"inlineSchema\": ")?;
        Deserializer::from_str(text).into_iter().next()?.ok()
    })
}

/// Where a client is that is used from `dir`, if no other place is set: next to where the package really is.
fn usual_client(dir: &Path) -> Option<PathBuf> {
    let mut packages = dir.ancestors().map(|dir| dir.join("node_modules/@prisma/client"));
    let package = canonical(&packages.find(|package| fsx::exists(package))?).ok()?;
    Some(package.parent()?.parent()?.join(".prisma/client"))
}
