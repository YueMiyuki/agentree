//! Deals with what tools keep about a checkout, and with what they share between checkouts.

use super::{Job, Model, Paths, Report, is_tracked, make_parent, outputs};
use crate::cargo;
use crate::deps::find_program;
use crate::dotenv;
use crate::env::{self, DIRENV, Plan};
use crate::fsx;
use crate::git;
use crate::index::{self, Index};
use crate::inherit;
use crate::listing::{self, Extras};
use crate::needles::expanded;
use crate::path::{canonical, file_name, from_git, leads_into, normalize};
use crate::policy;
use crate::python;
use crate::state::{Slot, draft_in};
use crate::{git::to_git, shell};
use anyhow::Result;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Directories in which tools for databases look for changes to make.
const MIGRATIONS: [&str; 4] = ["drizzle", "migrate", "migration", "migrations"];
/// Settings of Turborepo, and the file by which a checkout gets a cache of its own.
const TURBO: [&str; 2] = ["turbo.json", "turbo.jsonc"];
const TURBO_SETTINGS: &str = ".turbo/config.json";
const NX_CACHE: &str = ".nx/cache";
/// How notes begin about what a copied database lacks.
pub(super) const LACKING: &str = "the database was copied from the main checkout, which did not have";

impl Job<'_> {
    /// Removes build results that contain addresses of the main checkout's servers, and keeps build tools from
    /// taking such results out of a cache.
    pub(super) fn forget_addresses(
        &self,
        index: &Index,
        extras: &Extras,
        arrived: &Paths,
        plan: &mut Plan,
        report: &mut Report,
    ) -> Result<()> {
        if plan.changes.ports.is_empty() {
            return Ok(());
        }
        let copied = outputs::among(&self.top, &extras.ignored).into_iter().filter(|path| arrived.has(path));
        let (records, results): (Vec<_>, Vec<_>) = copied.partition(|path| policy::is_build_record(path));
        let address_in = |path: &Path| outputs::address_in(&self.top.join(path), &plan.changes.ports, &plan.replaced);
        let found = results.into_iter().filter_map(|path| Some((address_in(&path)?, path)));
        let (addresses, mut wrong): (Vec<String>, Vec<PathBuf>) = found.unzip();
        if let Some(address) = addresses.first() {
            // A compiler that believed its record would not build again what a package loses here. What belongs to no package
            // may be about any of them.
            let is_package = |dir: &&Path| index.find(&to_git(&dir.join("package.json"))).is_some();
            let package_of =
                |path: &PathBuf| path.ancestors().skip(1).find(is_package).unwrap_or(Path::new("")).to_owned();
            let built = wrong.iter().filter(|path| !policy::is_report(path));
            let losing: HashSet<PathBuf> = built.flat_map(|path| [PathBuf::new(), package_of(path)]).collect();
            wrong.extend(records.into_iter().filter(|record| losing.contains(&package_of(record))));
            self.leave_out(index, &wrong, arrived, &format!("it may contain {address}"), report)?;
            self.share_again(&Paths::new(&wrong), report);
        } else if plan.replaced.is_empty() {
            // Nothing says that settings with an address become part of what is built.
            return Ok(());
        }
        // All worktrees of a repository share a cache of these tools. They know that a result was made with other settings
        // only if somebody has told them the files.
        let is_other = |path: &Path, text: &String| env::read(&self.main().join(path)).as_ref() != Some(text);
        let others: Vec<&PathBuf> =
            plan.files.iter().filter(|(path, text)| is_other(path, text)).map(|(path, _)| path).collect();
        // Behind a link, a cache belongs to all who have such a link.
        let uses = |name: &str, own: &str| index.find(name.as_bytes()).is_some() && self.is_within(Path::new(own));
        if let Some(name) = TURBO.into_iter().find(|name| uses(name, TURBO_SETTINGS)) {
            let settings = fs::read_to_string(self.top.join(name)).unwrap_or_default();
            let settings: String = settings.lines().filter(|line| !line.trim_start().starts_with("//")).collect();
            let (_, list) = settings.split_once("\"globalDependencies\"").unwrap_or_default();
            let known: Vec<&[u8]> = list.split(']').next().unwrap_or(list).split('"').map(str::as_bytes).collect();
            if let Some(file) = others.iter().find(|path| !known.contains(&&*to_git(path))) {
                self.separate_turbo(arrived, report)?;
                report.notes.push(format!(
                    "Turborepo has its own cache here, because the globalDependencies in {name} do not name {}",
                    file.display()
                ));
            }
        }
        // Nx does not look at files that git ignores, whatever its settings say.
        if let Some(file) = others.first().filter(|_| uses("nx.json", NX_CACHE)) {
            let cache = self.top.join(from_git(NX_CACHE.as_bytes()));
            plan.variables.insert("NX_CACHE_DIRECTORY".into(), cache.to_string_lossy().into_owned());
            self.drop_copied(Path::new(NX_CACHE), arrived)?;
            report.notes.push(format!(
                "Nx may use a cache that all checkouts share, although {} is another one here; only agentree run and \
                 agentree env give this checkout its own",
                file.display()
            ));
        }
        Ok(())
    }

    /// Gives a checkout a build directory of its own for Cargo, if it would use one that is elsewhere. Crates have the
    /// same names in all checkouts, so one would run what another has built. Returns the own one, see [`Slot::cargo`].
    pub(super) fn separate_cargo(&self, index: &Index, extras: &Extras, plan: &mut Plan) -> Result<Option<PathBuf>> {
        let workspaces = cargo::workspaces(index, &[&self.top, self.main()]);
        let Some(first) = workspaces.first() else { return Ok(None) };
        let own = first.join("target");
        // Some projects have sources in a directory with this name.
        let has_files = is_tracked(index, &own) || extras.untracked.iter().any(|path| path.starts_with(&own));
        let own = Some(own).filter(|own| !has_files && self.is_within(own));
        if let Some(own) = &own {
            self.hide_target(index, extras, own)?;
        }
        let places = inherit::places(self.repo(), &self.site.store.all());
        let direnv = dotenv::variables(&env::read(&self.top.join(DIRENV)).unwrap_or_default());
        let variable = |name: &str| {
            // One that leads to a checkout is only for this shell: it may come from `agentree env`.
            let is_of_shell = |value: &Path| value.is_absolute() && places.iter().any(|place| leads_into(place, value));
            let given = || std::env::var(name).ok().filter(|value| !value.is_empty() && !is_of_shell(value.as_ref()));
            direnv.get(name).map(|value| expanded(value).to_string_lossy().into_owned()).or_else(given)
        };
        let outside = |dir| {
            let places = cargo::places_outside(&self.top, &self.top.join(dir), variable).into_iter();
            places.map(move |(name, place)| (dir, name, place))
        };
        let mut shared: Vec<(&PathBuf, &str, PathBuf)> = workspaces.iter().flat_map(outside).collect();
        shared.retain(|(_, name, _)| !plan.variables.contains_key(*name));
        let Some((dir, name, place)) = shared.first() else { return Ok(own) };
        let is_shared = |dir: &PathBuf| shared.iter().any(|(other, ..)| *other == dir);
        // One variable is for all workspaces. If only some of them need it, the user decides.
        let own = own.filter(|_| workspaces.iter().all(is_shared));
        let advice = if let Some(own) = &own {
            for (_, name, _) in &shared {
                plan.variables.insert((*name).into(), self.top.join(own).to_string_lossy().into_owned());
            }
            "only agentree run and agentree env give this one a directory of its own".to_owned()
        } else {
            let what = if dir.as_os_str().is_empty() { "this one".into() } else { dir.to_string_lossy() };
            format!("set {name} to a directory of its own before you build {what}")
        };
        let place = place.display();
        plan.notes
            .push(format!("Cargo builds all checkouts in {place}, where they replace each other's programs; {advice}"));
        Ok(own)
    }

    /// Makes git ignore the build directory `own` if the project does not say so. The rule is in the directory itself, as
    /// other tools do it for theirs. So it counts only in this checkout, also if somebody builds there without us.
    fn hide_target(&self, index: &Index, extras: &Extras, own: &Path) -> Result<()> {
        let rules = own.join(".gitignore");
        let is_known = extras.ignored.iter().any(|path| path == own);
        if is_known || !listing::ignored_among(&self.top, index, std::slice::from_ref(&rules))?.is_empty() {
            return Ok(());
        }
        make_parent(&self.top.join(rules))?;
        let draft = draft_in(&git::git_dir(&self.top)?)?;
        let mut files = [(".gitignore", "*\n"), cargo::TAG].into_iter();
        files.try_for_each(|(name, text)| fsx::write_by_draft(&self.top.join(own).join(name), &draft, text.as_bytes()))
    }

    /// Gives a checkout a cache of its own for Turborepo, which otherwise uses that of the main checkout.
    fn separate_turbo(&self, arrived: &Paths, report: &mut Report) -> Result<()> {
        for cache in [".turbo/cache", "node_modules/.cache/turbo"] {
            self.drop_copied(Path::new(cache), arrived)?;
        }
        let path = PathBuf::from(TURBO_SETTINGS);
        if !self.is_within(&path) {
            return Ok(());
        }
        let file = self.top.join(&path);
        let old = fs::read(&file).ok().and_then(|text| serde_json::from_slice(&text).ok());
        let mut settings: Map<String, Value> = old.unwrap_or_default();
        if settings.contains_key("cacheDir") {
            return Ok(());
        }
        settings.insert("cacheDir".into(), json!(".turbo/cache"));
        make_parent(&file)?;
        fsx::write_atomic(&file, &serde_json::to_vec_pretty(&settings)?)?;
        if git::ignored_among(&self.top, std::slice::from_ref(&path))?.is_empty() {
            report.notes.extend(self.repo().exclude(&[path]));
        }
        Ok(())
    }

    fn drop_copied(&self, path: &Path, arrived: &Paths) -> Result<()> {
        if arrived.has(path) && fsx::exists(&self.top.join(path)) { self.drop_output(path) } else { Ok(()) }
    }

    /// Says so if the databases that were copied from the main checkout may not fit the branch.
    pub(super) fn note_migrations(&self, model: &Model, index: &Index, report: &mut Report) {
        let Some(of_main) = &model.index else { return };
        let has = |index: &Index, path: &Path| index.find(&to_git(path)).is_some();
        let mut differing = index::differences(of_main, index);
        differing.extend(model.untracked.iter().cloned());
        let migrations = || differing.iter().filter(|path| is_migration(path));
        let unknown: Vec<&PathBuf> = migrations().filter(|path| !has(index, path)).collect();
        let is_pending = |path: &PathBuf| has(index, path) && !fsx::exists(&self.main().join(path));
        let pending: Vec<&PathBuf> = migrations().filter(|path| is_pending(path)).collect();
        let mut add = |note: String| {
            if !report.notes.contains(&note) {
                report.notes.push(note);
            }
        };
        if !unknown.is_empty() {
            let names = last_of(&unknown);
            add(format!("the copied database may have changes that this branch does not know: {names}"));
        }
        if !pending.is_empty() {
            let names = last_of(&pending);
            add(format!("{LACKING} these migrations of the branch: {names}"));
        }
        // Without migrations, a tool compares the database with the schema.
        let schema = differing.iter().find(|path| path.extension().is_some_and(|extension| extension == "prisma"));
        if let Some(schema) = schema.filter(|_| unknown.is_empty() && pending.is_empty()) {
            add(format!("{LACKING} the {} of the branch", schema.display()));
        }
    }

    /// Says which tools may use code of the main checkout for this one, because they find it in a place that both share.
    pub(super) fn note_shared_code(&self, index: &Index, report: &mut Report) {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        for environment in ["VIRTUAL_ENV", "CONDA_PREFIX"].iter().filter_map(|name| var(name)) {
            // One that is in the main checkout has a copy here.
            let is_outside = canonical(&environment).is_ok_and(|place| !place.starts_with(self.main()));
            if is_outside && python::has_packages_of(&self.needles, &environment) {
                report.notes.push(format!(
                    "programs of the Python environment {} run the code of the main checkout, here as well; to try this \
                     branch, make another one: python -m venv .venv{}{} -m pip install -e .",
                    environment.display(),
                    shell::THEN,
                    python::interpreter(Path::new(".venv")).display()
                ));
            }
        }
        let has_modules = |pom: String| pom.contains("<modules>") && is_installed_by_maven(&pom);
        if index.find(b"pom.xml").is_some() && fs::read_to_string(self.top.join("pom.xml")).is_ok_and(has_modules) {
            report.notes.push(
                "Maven finds the modules of the main checkout in ~/.m2 and uses them here as well; to avoid that, build \
                 with mvn verify instead of mvn install, and with -am if you name modules with -pl"
                    .into(),
            );
        }
        if var("GOWORK").is_none()
            && let Some(file) = self.go_work()
        {
            report.notes.push(format!(
                "{} lists the main checkout, so go does not build this one or takes the code from there; run it with \
                 GOWORK=off",
                file.display()
            ));
        }
    }

    /// The file above the checkout from which Go learns where modules are, if the main checkout is one of them.
    fn go_work(&self) -> Option<PathBuf> {
        let file = self.top.ancestors().map(|dir| dir.join("go.work")).find(|file| fsx::exists(file))?;
        let (dir, text) = (file.parent()?, fs::read_to_string(&file).ok()?);
        let mut paths = text.lines().filter_map(|line| line.trim().trim_start_matches("use ").split("//").next());
        let is_main = |path: &str| normalize(&dir.join(path.trim().trim_matches('"'))).starts_with(self.main());
        (dir != self.top && paths.any(is_main)).then_some(file)
    }

    /// Lets direnv load the settings of the checkout if the user allows those of the main checkout.
    pub(super) fn allow_direnv(&self, slot: &Slot, plan: &Plan) {
        let (original, copy) = (self.main().join(DIRENV), self.top.join(DIRENV));
        let (Some(text), Some(new)) = (env::read(&original), env::read(&copy)) else { return };
        let moved = self.needles.replace(text.as_bytes());
        let ours = plan.lead_direnv(&dotenv::rewrite(&String::from_utf8_lossy(&moved), &slot.changes));
        // For shells, the name of a directory can be a command, too.
        let (main, top) = (self.main().to_string_lossy(), self.top.to_string_lossy());
        let is_harmless = |c: char| c.is_alphanumeric() || "-_.".contains(c) || main.contains(c);
        let is_loaded = |path: &PathBuf| loads(&new, &String::from_utf8_lossy(&to_git(path)));
        // The user has to decide about commands that somebody has added in the checkout, and about settings that lead to
        // the main checkout. The file can also load others, which an agent may write from its sandbox.
        if (self.repo().runs_code)(&self.top)
            && new == ours
            && top.chars().all(is_harmless)
            && !slot.tracked.keys().any(is_loaded)
            && decision(&original, &text) == Some(true)
            && decision(&copy, &new).is_none()
            && let Some(direnv) = find_program("direnv")
        {
            let mut command = std::process::Command::new(direnv);
            command.arg("allow").arg(&copy).current_dir(&self.top).env(shell::NESTED, "1");
            // Without it, direnv asks the user.
            let _ = shell::output_within(&mut command, std::time::Duration::from_secs(5));
        }
    }
}

/// Whether `mvn install` has put a project into the repository that Maven keeps for all projects of the user.
fn is_installed_by_maven(pom: &str) -> bool {
    let value = |text: &str, name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        Some(rest.split_once('<')?.0.trim().to_owned())
    };
    let own = pom.split_once("</parent>").map_or(pom, |(_, rest)| rest);
    let (Some(name), Some(home)) = (value(own, "artifactId"), std::env::home_dir()) else { return false };
    // Without a group of its own, the project has that of its parent.
    let mut groups = [own, pom].into_iter().filter_map(|text| value(text, "groupId"));
    groups.any(|group| {
        let place = home.join(".m2/repository").join(group.replace('.', "/")).join(&name);
        fsx::exists(&place.join("maven-metadata-local.xml"))
    })
}

fn is_migration(path: &Path) -> bool {
    let is_code = path
        .extension()
        .is_some_and(|extension| !["json", "lock", "md", "toml"].iter().any(|other| extension == *other));
    let mut dirs = path.parent().into_iter().flat_map(Path::iter);
    is_code
        && dirs.any(|dir| {
            MIGRATIONS.iter().any(|known| dir == *known) || dir == "versions" && path.iter().any(|dir| dir == "alembic")
        })
}

/// The name of the last migration and how many others there are.
fn last_of(migrations: &[&PathBuf]) -> String {
    let Some(last) = migrations.iter().max() else { return String::new() };
    // Prisma calls every file the same and gives the name to the directory.
    let name = match file_name(last) {
        name if name.starts_with("migration.") => last.parent().map(file_name).unwrap_or(name),
        name => name,
    };
    if migrations.len() > 1 { format!("{name} and {} more", migrations.len() - 1) } else { name }
}

/// Whether settings for direnv load the file at `path`, seen from their directory. It counts as loaded if that is not clear.
fn loads(settings: &str, path: &str) -> bool {
    let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    let is_same = |word: &&str| {
        let last = name(word);
        match last.find(['*', '?', '[', '$']) {
            Some(at) if at > 0 => name(path).starts_with(&last[..at]),
            _ => *word == path || word.ends_with(&format!("/{path}")),
        }
    };
    let dir = path.rsplit_once('/').map_or(".", |(dir, _)| dir);
    let is_dir = |word: &str| word == dir || word.ends_with(&format!("/{dir}"));
    // Here, a name in braces is the same as without.
    let settings = settings.replace(['{', '}'], "").replace("$PWD", ".");
    let lines = settings.lines().filter(|line| !line.trim_start().starts_with('#'));
    lines.flat_map(|line| line.split([';', '&', '|', '(', ')', '`'])).any(|command| {
        let words = command.split_whitespace().take_while(|word| !word.starts_with('#'));
        let words = words.flat_map(|word| word.split(['"', '\'', '=', '<', '>', ',']));
        let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
        let at = words.iter().position(|word| matches!(*word, "dotenv" | "dotenv_if_exists"));
        // From a directory, all of these load the file with the usual name.
        let takes_dirs = at.is_some() || words.iter().any(|word| word.starts_with("source_env"));
        match at.map(|at| words.get(at + 1)) {
            // Without the name of a file, direnv loads this one.
            Some(None) => path == ".env",
            Some(Some(file)) if file.starts_with('$') && !file.contains('/') => true,
            _ => words.iter().any(|word| is_same(word) || takes_dirs && is_dir(word.trim_end_matches('/'))),
        }
    })
}

/// Whether the user has told direnv to load a file with this text. `None` if the user has not decided. It names its records
/// after a hash of the path and of what is allowed, and who denies a file does that for any text.
fn decision(file: &Path, text: &str) -> Option<bool> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let data = var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local/share")))?.join("direnv");
    let is_recorded = |kind: &str, text: &str| {
        let hash = Sha256::digest(format!("{}\n{text}", file.display()));
        let name: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        fsx::exists(&data.join(kind).join(name))
    };
    if is_recorded("deny", "") { Some(false) } else { is_recorded("allow", text).then_some(true) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_counts_as_loaded_if_the_settings_for_direnv_may_name_it() {
        for (settings, path) in [
            ("use node\n  dotenv # settings\n", ".env"),
            ("dotenv_if_exists .env.local; dotenv_if_exists; use node", ".env"),
            ("set -a; . ./.env; set +a", ".env"),
            ("[ -f .env ] && source \"$PWD/.env\"", ".env"),
            ("export $(grep -v '#' .env | xargs)", ".env"),
            ("dotenv ${FILE}", ".env"),
            ("for file in {.env,.env.test}; do . $file; done", ".env.test"),
            ("for file in .env*; do . $file; done", "api/.env.test"),
            ("dotenv .env.${STAGE:-test}", ".env.test"),
            ("dotenv api/.env", "api/.env"),
            ("dotenv .", ".env"),
            ("dotenv_if_exists \"${PWD}/\"", ".env"),
            ("source_env api", "api/.envrc"),
            ("source_env_if_exists ./api/", "api/.envrc"),
        ] {
            assert!(loads(settings, path), "{settings}");
        }
        for (settings, path) in [
            ("dotenv .env.local\ndotenv \"${PWD}/.env.local\"", ".env"),
            ("# dotenv\nPATH_add bin # .env", ".env"),
            ("dotenv", "api/.env"),
            ("dotenv .env.$STAGE", ".env"),
            ("export APP_ENV=dev NAME=$USER", ".env"),
            ("dotenv api; PATH_add .", ".env"),
        ] {
            assert!(!loads(settings, path), "{settings}");
        }
    }
}
