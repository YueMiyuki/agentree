//! Docker Compose projects.
//!
//! Compose finds the containers, networks and volumes of a project by its name. Without our help that is
//! the name of the directory with the Compose file, or one that the file sets. Both can be the same in
//! every checkout, and then `docker compose down -v` deletes the data of the main checkout.
//!
//! So a checkout has one more Compose file, which Compose reads after those of the project. It gives the project
//! another name, and it replaces whatever would still be the same everywhere. See [`Separation`].

mod model;
mod notes;

pub use model::{Model, Names, Separation};
pub use notes::{about_files, about_start};

use crate::containers::{PATIENCE, are_started_in, program};
use crate::dotenv::{self, Changes};
use crate::env::{DIRENV, named, read};
use crate::git::{self, Repo};
use crate::index::{Index, mtime_ns};
use crate::path::{file_name, normalize};
use crate::shell::{self, quoted};
use crate::state::{Slot, now};
use crate::{fsx, par};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// The variables by which Compose finds a project and its files.
pub const NAME: &str = "COMPOSE_PROJECT_NAME";
pub const FILES: &str = "COMPOSE_FILE";
/// What stands between two files there, if it is not what is usual on the system.
pub const SEPARATOR: &str = "COMPOSE_PATH_SEPARATOR";

/// Every note about containers begins with this, so that we find those that no longer hold.
pub const NOTE: &str = "Compose: ";
/// Every note about data of the main checkout that somebody can delete in another one contains this.
pub const DANGER: &str = " down -v deletes the main checkout's data";

/// Compose takes the first of these files that exists.
const MAIN: [&str; 4] = ["compose.yaml", "compose.yml", "docker-compose.yml", "docker-compose.yaml"];
/// It adds the first of these.
const OVERRIDE: [&str; 4] =
    [OURS, "compose.override.yaml", "docker-compose.override.yml", "docker-compose.override.yaml"];
/// The name of our file if it is beside those of a project. Compose tries it first, so our file counts even if somebody
/// makes another one.
const OURS: &str = "compose.override.yml";

/// Words in the names of files that are for other machines.
const ELSEWHERE: [&str; 4] = ["deploy", "prod", "production", "staging"];

/// The name of a file of ours begins with this if it is not beside those of the project.
const PRIVATE: &str = "agentree-compose";
/// The name of the project when we ask Compose. What contains it differs between checkouts already.
const PROJECT: &str = "agentree-project";

/// How many answers of Compose we remember, unless a single checkout needs more.
const REMEMBERED: usize = 500;
/// Seconds after which we ask again although Compose has failed. The reason may lie outside of the files.
const RETRY: u64 = 10 * 60;
/// How many times we give Compose more variables that it demands. It names those of one file after the other.
const ROUNDS: usize = 10;

/// Whether one of these words is in the name of a file.
fn has_word(name: &str, words: &[&str]) -> bool {
    name.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| words.contains(&word))
}

/// Whether a file is for another machine, according to its name.
pub fn is_for_elsewhere(name: &str) -> bool {
    has_word(name, &ELSEWHERE)
}

/// Whether a file has the name of a Compose file that people use on this machine. See also [`is_for_compose`].
pub fn is_compose_file(name: &str) -> bool {
    let stem = name.strip_suffix(".yml").or_else(|| name.strip_suffix(".yaml")).unwrap_or_default();
    has_word(stem, &["compose"]) && !is_for_elsewhere(stem) && !has_word(stem, &dotenv::SAMPLES)
}

/// Whether a file with such a name is for Compose. Workflows and settings of other programs can be called so, too.
pub fn is_for_compose(file: &Path) -> bool {
    let is_part = |line: &str| {
        let line = line.trim_start_matches(['\u{feff}', '{', '"', '\'']);
        ["include", "networks", "services", "volumes"].iter().any(|part| line.starts_with(part))
    };
    read(file).is_none_or(|text| text.trim().is_empty() || text.lines().any(is_part))
}

/// A name for the project in the directory `dir` of a checkout. See [`Slot::project_prefix`].
fn project_name(prefix: &str, dir: &Path) -> String {
    let mut name = prefix.to_owned();
    for part in dir {
        name.push('-');
        name.push_str(&part.to_string_lossy());
    }
    name.make_ascii_lowercase();
    name.retain(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    name.trim_start_matches(['-', '_']).to_owned()
}

/// What Compose calls a project in this directory if nothing else gives it a name.
pub fn usual_name(dir: &Path) -> String {
    project_name(&file_name(dir), Path::new(""))
}

/// The projects of a checkout. We have not given a name to one of them: whoever names a file goes past ours, and then Compose
/// calls the project like the directory. No other checkout of the repository has that name.
pub fn projects_of(slot: &Slot) -> Vec<String> {
    let mut projects = slot.compose.clone();
    let name = usual_name(&slot.path);
    // In his own worktree, somebody may have containers and data already.
    if !projects.is_empty() && !slot.adopted && are_started_in(&slot.path, &name) {
        projects.push(name);
    }
    projects
}

fn digest(value: &(impl std::fmt::Debug + ?Sized)) -> String {
    Sha256::digest(format!("{value:?}")).iter().take(12).map(|byte| format!("{byte:02x}")).collect()
}

/// The text of a file of ours that is beside those of a project.
fn marked(text: &str) -> String {
    let advice = "for this checkout alone. After a change of other Compose files, run: agentree adopt";
    // It does not see that git ignores the file.
    let text = format!("# prettier-ignore\n{text}");
    format!("{}{advice}\n{text}", mark(&text))
}

fn mark(text: &str) -> String {
    format!("# Made by agentree ({}) ", digest(text))
}

/// Whether a file beside those of a project is ours. One that somebody has edited is not.
pub fn is_ours(file: &Path) -> bool {
    let is_as_we_wrote_it =
        |all: String| all.split_once('\n').is_some_and(|(head, text)| head.starts_with(&mark(text)));
    OVERRIDE.contains(&&*file_name(file)) && read(file).is_some_and(is_as_we_wrote_it)
}

/// Whether Compose finds a file by itself.
fn is_main(file: &Path) -> bool {
    MAIN.contains(&&*file_name(file))
}

/// The files that people mean if they start Compose in a directory without naming any. If it would find none, that is
/// the only one of `known`.
fn usual_files(dir: &Path, known: &[PathBuf]) -> Vec<PathBuf> {
    let first = |names: &[&str]| names.iter().map(|name| dir.join(name)).find(|file| file.is_file() && !is_ours(file));
    match (first(&MAIN), known) {
        (Some(main), _) => [main].into_iter().chain(first(&OVERRIDE)).collect(),
        (None, [only]) => vec![only.clone()],
        (None, _) => Vec::new(),
    }
}

/// What stands between two files in the variable for them.
fn separator(variables: &BTreeMap<String, String>) -> &str {
    let usual = if cfg!(windows) { ";" } else { ":" };
    variables.get(SEPARATOR).filter(|separator| !separator.is_empty()).map_or(usual, String::as_str)
}

/// The files that the project chooses in an environment file with these variables, as it names them. Empty if Compose
/// is to find them by itself.
pub fn chosen_files(variables: &BTreeMap<String, String>) -> Vec<String> {
    let files = variables.get(FILES).map_or("", String::as_str).split(separator(variables));
    let files = files.filter(|file| !file.is_empty()).map(str::to_owned);
    let is_ours = |file: &String| file_name(Path::new(file)).starts_with(PRIVATE);
    let (ours, files): (Vec<String>, Vec<String>) = files.partition(is_ours);
    // We name them for the sake of our file if the project leaves it to Compose. See [`Project::private_name`].
    if ours.iter().any(|own| own.contains(&digest(&files))) { Vec::new() } else { files }
}

/// The text of an environment file without our file.
pub fn without_ours(text: &str) -> String {
    let variables = dotenv::variables(text);
    if !variables.get(FILES).is_some_and(|files| files.contains(PRIVATE)) {
        return text.to_owned();
    }
    let chosen = chosen_files(&variables);
    let before = (!chosen.is_empty()).then(|| chosen.join(separator(&variables)));
    dotenv::reset(text, FILES, before.as_deref())
}

/// Size of files, and time of their last change in nanoseconds since 1970.
pub type State = BTreeMap<PathBuf, (u64, i64)>;

pub fn state_of(files: impl IntoIterator<Item = PathBuf>) -> State {
    let state = |file: PathBuf| {
        let meta = std::fs::metadata(&file).ok().filter(std::fs::Metadata::is_file)?;
        // JSON can only hold Unicode.
        file.to_str()?;
        Some((file, (meta.len(), i64::try_from(mtime_ns(&meta)).ok()?)))
    };
    files.into_iter().filter_map(state).collect()
}

/// Compose files, and whatever else Compose or direnv would find in their directories or at the top of a checkout.
pub fn with_neighbours<'a>(top: &Path, files: impl IntoIterator<Item = &'a PathBuf>) -> BTreeSet<PathBuf> {
    let mut found: BTreeSet<PathBuf> = files.into_iter().cloned().collect();
    // Without a Compose file, settings lead nowhere.
    let settings: &[&str] = if found.is_empty() { &[] } else { &[".env", DIRENV] };
    let dirs = found.iter().filter_map(|file| file.parent()).chain([top]);
    let dirs: BTreeSet<PathBuf> = dirs.map(Path::to_path_buf).collect();
    let names = || MAIN.iter().chain(&OVERRIDE).chain(settings);
    let usual = dirs.iter().flat_map(|dir| names().map(|name| dir.join(name)));
    found.extend(usual.filter(|file| !is_ours(file)));
    found
}

/// Whether containers of a checkout need other names and ports, because somebody has changed Compose files or the
/// settings that lead to them. Without Docker, nobody can tell which ones.
pub fn should_ask_again(slot: &Slot) -> bool {
    program().is_some() && has_changed(slot)
}

fn has_changed(slot: &Slot) -> bool {
    let read_index = |repo: Repo| Index::read(&git::git_dir(&slot.path)?.join("index"), repo.oid_len());
    // A merge can bring projects in other directories.
    let tracked = Repo::find(&slot.path).and_then(read_index).map(|index| named(&index, is_compose_file));
    let tracked: Vec<PathBuf> = tracked.unwrap_or_default().iter().map(|path| slot.path.join(path)).collect();
    state_of(with_neighbours(&slot.path, slot.compose_files.keys().chain(&tracked))) != slot.compose_files
}

/// Compose files and the files that they name, such as those that they include, with what is in them.
fn sources(files: &[PathBuf]) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut open = files.to_vec();
    while let Some(file) = open.pop() {
        if found.contains_key(&file) {
            continue;
        }
        let text = read(&file).unwrap_or_default();
        if is_yaml(&file) {
            let dir = file.parent().unwrap_or(&file);
            // Comments often name files that somebody can use instead.
            let lines = text.lines().filter(|line| !line.trim_start().starts_with('#'));
            let words = lines.flat_map(|line| line.split(|c: char| c.is_whitespace() || "\"':,=[]{}".contains(c)));
            let paths = words.filter(|word| word.contains(['.', '/'])).map(|word| normalize(&dir.join(word)));
            open.extend(paths.filter(|path| path.is_file()));
        }
        found.insert(file, text);
    }
    found
}

fn is_yaml(file: &Path) -> bool {
    file.extension().is_some_and(|extension| extension == "yaml" || extension == "yml")
}

/// The name that a Compose file gives to its project.
fn name_in(text: &str) -> Option<&str> {
    let value = text.lines().find_map(|line| line.strip_prefix("name:"))?;
    Some(value.split(" #").next()?.trim().trim_matches(['"', '\'']))
}

/// The name that an environment file gives to a project.
pub fn name_set_in(file: &Path) -> Option<String> {
    dotenv::variables(&read(file)?).remove(NAME).filter(|name| !name.is_empty())
}

/// What Compose calls the project of some files. `set` is the name in the settings that it reads, and `home` the directory
/// of the first file. `None` if that depends on a variable.
fn name_of(set: Option<String>, home: &Path, files: &[PathBuf], sources: &BTreeMap<PathBuf, String>) -> Option<String> {
    let written = || files.iter().rev().find_map(|file| name_in(&sources[file])).map(str::to_owned);
    let name = set.filter(|name| !name.is_empty()).or_else(written).unwrap_or_else(|| file_name(home));
    (!name.contains('$')).then(|| project_name(&name, Path::new("")))
}

/// Gives the projects of a checkout their names. What is one project in the main checkout is one here, and what is
/// separate there is separate here.
pub fn name_all(projects: &mut [Project], prefix: &str) {
    for at in 0..projects.len() {
        if projects[at].is_usual && projects[at].files.is_empty() {
            // People have to name the files, and the settings in the directory are for the first one.
            let is_there = |other: &&Project| !other.is_usual && other.dir == projects[at].dir;
            if let Some(first) = projects.iter().find(is_there) {
                projects[at].name_in_main = first.name_in_main.clone();
            }
        }
        let (before, rest) = projects.split_at_mut(at);
        let project = &mut rest[0];
        let Some(in_main) = &project.name_in_main else { continue };
        if let Some(same) = before.iter().find(|other| other.name_in_main == project.name_in_main) {
            project.name.clone_from(&same.name);
        } else if before.iter().any(|other| other.name == project.name) {
            project.name = project_name(prefix, Path::new(in_main));
        }
    }
}

/// The name here for a project that is called `in_main` in the main checkout.
pub fn new_name(projects: &[Project], prefix: &str, in_main: &str) -> String {
    let known = projects.iter().find(|project| project.is_in_main(in_main));
    known.map_or_else(|| project_name(prefix, Path::new(in_main)), |project| project.name.clone())
}

/// What a project claims, or why Compose cannot tell.
pub type Answer = Result<Model, String>;

/// A project as somebody starts it in one directory of a checkout.
#[derive(Clone)]
pub struct Project<'a> {
    top: &'a Path,
    main: &'a Path,
    /// Relative to the top of the checkout.
    pub dir: PathBuf,
    pub name: String,
    /// What it is called in the main checkout. `None` if that depends on a variable.
    name_in_main: Option<String>,
    /// Without ours. Empty if people have to name the files each time.
    pub files: Vec<PathBuf>,
    /// See [`chosen_files`].
    chosen: Vec<String>,
    separator: String,
    /// What the environment file in the directory sets in the main checkout.
    variables: BTreeMap<String, String>,
    /// All files that the answer of Compose depends on, with what is in them.
    sources: BTreeMap<PathBuf, String>,
    /// `None` if there is no Compose, or nothing to ask.
    pub answer: Option<Answer>,
    /// Whether people can mean it without options, so that a name and a file of ours lead to what the checkout has of its
    /// own. Otherwise nobody finds them.
    pub is_usual: bool,
    /// Whether it stays as it is although people can mean it without options, because somebody has given it a name in his
    /// own worktree. There may be containers and data already.
    pub is_left: bool,
    /// Files that we must not add, because git would show them, or hide those that somebody makes later.
    pub exposed: Vec<PathBuf>,
}

/// Numbers that stand for the values of variables when we ask Compose. This way we see where a variable is used whose
/// value may differ between checkouts. Each comes with the name of the variable, and with its port in the main checkout if
/// we know one.
type StandIns = BTreeMap<u16, (String, Option<u16>)>;

impl<'a> Project<'a> {
    /// `top` and `main` are the checkout and the main one. `known` are Compose files in the directory. `variables` is
    /// what the environment file there sets in the main checkout.
    pub fn new(
        top: &'a Path,
        main: &'a Path,
        prefix: &str,
        dir: PathBuf,
        known: &[PathBuf],
        mut variables: BTreeMap<String, String>,
    ) -> Self {
        let place = top.join(&dir);
        let chosen = chosen_files(&variables);
        let files: Vec<PathBuf> = chosen.iter().map(|file| normalize(&place.join(file))).collect();
        let files = if files.is_empty() { usual_files(&place, known) } else { files };
        let separator = separator(&variables).to_owned();
        [NAME, FILES, SEPARATOR].iter().for_each(|name| drop(variables.remove(*name)));
        let sources = sources(&files);
        // The first file decides, so that it is the same project wherever people start it.
        let home = files.first().and_then(|file| file.parent()?.strip_prefix(top).ok()).unwrap_or(&dir);
        let mut project = Self {
            top,
            main,
            name: project_name(prefix, home),
            name_in_main: None,
            dir,
            files,
            chosen,
            separator,
            variables,
            sources,
            answer: None,
            is_usual: true,
            is_left: false,
            exposed: Vec::new(),
        };
        project.name_in_main = project.find_name_in_main();
        project
    }

    fn find_name_in_main(&self) -> Option<String> {
        // direnv makes variables of what is in the nearest file, and Compose prefers them.
        let settings = [self.dir.join(DIRENV), DIRENV.into(), self.dir.join(".env")];
        let set = settings.iter().find_map(|file| name_set_in(&self.main.join(file)));
        name_of(set, &self.main.join(self.home()), &self.files, &self.sources)
    }

    /// The project with a file that Compose reads only if somebody names it.
    pub fn of_file(&self, file: &Path) -> Self {
        let files = vec![file.to_path_buf()];
        let mut project = Self { sources: sources(&files), files, chosen: Vec::new(), is_usual: false, ..self.clone() };
        // The file can say another one.
        project.name_in_main = project.find_name_in_main();
        project
    }

    /// Whether Compose reads a file for the project.
    pub fn reads(&self, file: &Path) -> bool {
        self.sources.contains_key(file)
    }

    /// Whether it has this name in the main checkout.
    pub fn is_in_main(&self, name: &str) -> bool {
        self.name_in_main == Some(project_name(name, Path::new("")))
    }

    /// Its directory in words.
    pub fn place(&self) -> String {
        if self.dir.as_os_str().is_empty() { "the top directory".into() } else { self.dir.display().to_string() }
    }

    pub fn model(&self) -> Option<&Model> {
        self.answer.as_ref()?.as_ref().ok()
    }

    /// New names for what the project makes.
    pub fn names(&self) -> Names {
        self.model().map(|model| model.names(&self.name, self.name_in_main.as_deref())).unwrap_or_default()
    }

    /// The path of a file as people write it at the top of the checkout.
    pub fn word_for(&self, file: &Path) -> String {
        quoted(&file.strip_prefix(self.top).unwrap_or(file).to_string_lossy())
    }

    /// The directory in which Compose looks for the environment file of the project. Relative to the top of the checkout
    /// if it is there.
    pub fn home(&self) -> PathBuf {
        let dir = self.files.first().and_then(|file| file.parent());
        dir.map_or_else(|| self.dir.clone(), |dir| dir.strip_prefix(self.top).unwrap_or(dir).to_path_buf())
    }

    /// All Compose files that it is made of.
    pub fn compose_files(&self) -> impl Iterator<Item = &PathBuf> {
        self.sources.keys().filter(|file| is_yaml(file))
    }

    /// Where Compose finds a file of ours by itself, also from the directories below. `None` if the project has such a
    /// file, because Compose reads only one, if it chooses its files, or if git would show ours.
    pub fn place_beside(&self) -> Option<PathBuf> {
        let [file] = &self.files[..] else { return None };
        let is_found = self.is_usual && self.chosen.is_empty() && is_main(file);
        is_found.then(|| self.dir.join(OURS)).filter(|path| !self.exposed.contains(path))
    }

    /// Whether people who start the project as they do in the main checkout miss a file of ours to which only variables
    /// lead. `has_volumes` tells whether that happens without a message.
    pub fn is_easily_missed(&self, has_volumes: bool) -> bool {
        if MAIN.iter().any(|name| self.top.join(&self.dir).join(name).is_file()) {
            // Compose finds this one from the directories below as well, but not the variables.
            has_volumes
        } else {
            // They have to name the file, and that makes Compose ignore the variables.
            self.chosen.is_empty()
        }
    }

    /// The name of our file if it is in a directory that belongs to the checkout but not to the project. It shows
    /// whether the project itself names its files.
    pub fn private_name(&self) -> String {
        let parts = self.dir.iter().map(|part| format!("-{}", part.to_string_lossy()));
        let mark = if self.chosen.is_empty() { format!("-{}", digest(&self.file_names())) } else { String::new() };
        format!("{PRIVATE}{}{mark}.yaml", parts.collect::<String>())
    }

    /// The names of its files for the environment file in its directory.
    fn file_names(&self) -> Vec<String> {
        let names = || self.files.iter().map(|file| file_name(file)).collect();
        if self.chosen.is_empty() { names() } else { self.chosen.clone() }
    }

    /// The text of our file.
    pub fn file_for(&self, separation: &Separation) -> String {
        marked(&separation.file_for(&self.name))
    }

    /// Whether the project has the same name here and in the main checkout if no settings give it one.
    pub fn has_fixed_name(&self) -> bool {
        let name_in = |top: &Path| name_of(None, &top.join(self.home()), &self.files, &self.sources);
        name_in(self.top) == name_in(self.main)
    }

    /// What Compose calls the project if it goes past our file. `settings` are those that it reads.
    fn name_with(&self, settings: &BTreeMap<String, String>) -> Option<String> {
        name_of(settings.get(NAME).cloned(), &self.top.join(self.home()), &self.files, &self.sources)
    }

    /// Whether Compose finds what the checkout has of its own without options: the name of the project, and
    /// `separation`. `has_file` tells whether there is a file of ours, and `settings` is what the environment file says.
    pub fn is_found(&self, separation: &Separation, has_file: bool, settings: &BTreeMap<String, String>) -> bool {
        let is_beside = has_file && self.place_beside().is_some();
        let is_chosen = settings.get(FILES).is_some_and(|files| files.contains(PRIVATE));
        let has_name = settings.get(NAME).map_or(is_beside || !self.has_fixed_name(), |name| *name == self.name);
        has_name && (separation.is_empty() || is_beside || is_chosen)
    }

    /// Variables that lead Compose to the project, and to our file `own` if Compose does not find it by itself. A program
    /// may start Compose in another directory, so it needs whole paths.
    pub fn settings(&self, own: Option<&Path>, is_for_program: bool) -> Vec<(&'static str, String)> {
        let mut settings = vec![(NAME, self.name.clone())];
        if let Some(own) = own.filter(|_| self.place_beside().is_none()) {
            let whole = || self.files.iter().map(|file| file.to_string_lossy().into_owned()).collect();
            let mut files = if is_for_program { whole() } else { self.file_names() };
            files.push(own.to_string_lossy().into_owned());
            settings.push((FILES, files.join(&self.separator)));
        }
        if is_for_program && self.separator != separator(&BTreeMap::new()) {
            settings.push((SEPARATOR, self.separator.clone()));
        }
        settings
    }

    /// A command that is right whatever variables and environment files say.
    pub fn command(&self, own: Option<&Path>) -> String {
        let files = self.files.iter().map(PathBuf::as_path).chain(own);
        let options = files.map(|file| format!(" -f {}", quoted(&file.to_string_lossy())));
        format!("docker compose --project-name {}{} up", self.name, options.collect::<String>())
    }

    /// The variables with ports: those that the project sets, and those that its Compose files name with a default. We
    /// set some of these ourselves for programs that run in a checkout.
    fn stand_ins(&self) -> StandIns {
        let mut values: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        for (name, value) in self.sources.values().flat_map(|text| defaults(text)) {
            // One number cannot stand for several ports.
            let known = values.entry(name).or_insert(Some(value));
            *known = known.filter(|known| *known == value);
        }
        values.extend(self.variables.iter().map(|(name, value)| (name.as_str(), Some(value.as_str()))));
        let mut found = StandIns::new();
        for (name, value) in values.into_iter().filter(|(name, _)| name.to_ascii_uppercase().contains("PORT")) {
            let Some(port) = value.and_then(|value| value.parse::<u16>().ok()) else { continue };
            // Neighbours stay neighbours, because there are ranges of ports. Low numbers are often written down in
            // Compose files, so they cannot stand for others.
            let mut numbers = (32..64).map(|high| port ^ (high << 10));
            let number = numbers.find(|number| *number >= 1024 && !found.contains_key(number));
            found.extend(number.map(|number| (number, (name.to_owned(), Some(port)))));
        }
        found
    }

    /// Identifies all that the answer depends on, except for variables of this process.
    fn key(&self, undo: &Changes) -> String {
        let relative = |file: &Path| file.strip_prefix(self.top).unwrap_or(file).to_path_buf();
        let content = |(file, text): (&PathBuf, &String)| {
            // Environment files differ between checkouts, but not in what they mean.
            let mut variables = dotenv::variables(&dotenv::rewrite(text, undo));
            variables.retain(|name, _| ![NAME, FILES].contains(&&**name));
            (relative(file), if is_yaml(file) { text.clone() } else { format!("{variables:?}") })
        };
        let sources: Vec<_> = self.sources.iter().map(content).collect();
        let files: Vec<_> = self.files.iter().map(|file| relative(file)).collect();
        // Paths that leave a checkout lead to the same places from all those beside it.
        digest(&(self.top.parent(), &self.dir, files, sources, &self.variables, self.is_usual))
    }

    /// Lets Compose put the project together. `args` are the command and its options. `private` is a directory for files
    /// that nobody else may read.
    fn put(&self, program: &Path, private: &Path, stand_ins: &StandIns, args: &[&str]) -> Answer {
        let dir = self.top.join(&self.dir);
        let mut command = Command::new(program);
        command.current_dir(&dir).env("PWD", &dir).args(["compose", "--project-name", PROJECT]);
        command.args(self.files.iter().flat_map(|file| ["-f".as_ref(), file.as_os_str()]));
        // The answer holds for all checkouts. This one may have other settings than the main one, and somebody may have
        // started us in the session of a third one.
        let here = read(&self.top.join(self.home()).join(".env")).unwrap_or_default();
        let known = dotenv::variables(&here);
        let is_other = |(name, value): &(&String, &String)| known.get(*name) != Some(value) && !value.contains('$');
        let mut settings: BTreeMap<&str, String> =
            self.variables.iter().filter(is_other).map(|(name, value)| (name.as_str(), value.clone())).collect();
        settings.extend(stand_ins.iter().map(|(number, (name, _))| (name.as_str(), number.to_string())));
        // A branch may come from a stranger and can set any variable. In the environment of a process, some say which
        // programs Docker starts. From a file, Compose only takes values.
        let own = private.join(format!("compose-{}-{}.env", std::process::id(), digest(&(&self.dir, &self.files))));
        let text = settings.iter().fold(here, |text, (name, value)| dotenv::set(&text, name, value));
        fsx::write_private(&own, text.as_bytes()).map_err(|error| format!("{error:#}"))?;
        command.arg("--env-file").arg(&own);
        for name in ["PORT", "AGENTREE_PORT", "AGENTREE_SUFFIX"].into_iter().chain(settings.into_keys()) {
            command.env_remove(name);
        }
        command.args(args).args(["--format", "json"]);
        if !self.is_usual {
            // It may be only a part of a project.
            command.arg("--no-consistency");
        }
        // Otherwise Compose would load files from wherever a branch says, with values of variables in the address. This
        // is the last word, so that no variable of the project can change it.
        command.envs(["GIT", "OCI"].map(|kind| (format!("COMPOSE_EXPERIMENTAL_{kind}_REMOTE"), "false")));
        let output = shell::output_within(&mut command, PATIENCE);
        let _ = std::fs::remove_file(&own);
        let output = output.map_err(|error| format!("{error:#}"))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        serde_json::from_slice(&output.stdout).map_err(|error| format!("cannot read its answer: {error}"))
    }

    /// Asks Compose what the project claims. If people have to name its only file, that may be a part for others.
    fn ask(&self, program: &Path, private: &Path, undo: &Changes) -> Answer {
        let answer = self.ask_about_all(program, private, undo);
        match &self.files[..] {
            [file] if answer.is_err() && self.is_usual && self.chosen.is_empty() && !is_main(file) => {
                let mut part = self.of_file(file).ask_about_all(program, private, undo);
                part.iter_mut().for_each(|model| model.is_part = true);
                part.or(answer)
            }
            _ => answer,
        }
    }

    fn ask_about_all(&self, program: &Path, private: &Path, undo: &Changes) -> Answer {
        let all = ["--profile", "*", "config"];
        let mut stand_ins = self.stand_ins();
        let mut answer = self.put(program, private, &stand_ins, &all);
        // Whatever else we try, this is what people see if they ask Compose themselves.
        let message = answer.as_ref().err().cloned().unwrap_or_default();
        for _ in 0..ROUNDS {
            let new = answer.as_ref().err().map(|message| demanded(message, &stand_ins)).unwrap_or_default();
            if new.is_empty() {
                break;
            }
            stand_ins.extend(new);
            answer = self.put(program, private, &stand_ins, &all);
        }
        // Services that nobody starts here can name files that nobody has here.
        if answer.as_ref().is_err_and(|message| message.contains("env file")) {
            answer = self.put(program, private, &stand_ins, &[&all[..], &["--no-env-resolution"]].concat());
        }
        let mut model = answer.or_else(|_| {
            // Docker may explain below how to use it.
            let reason = message.lines().find(|line| !line.is_empty() && !line.contains("level=warning"));
            let reason = reason.unwrap_or_default().replace(&format!("{}{MAIN_SEPARATOR}", self.top.display()), "");
            if !self.sources.values().any(|text| text.contains("profiles:")) {
                return Err(reason);
            }
            let mut usual = self.put(program, private, &stand_ins, &["config"]).map_err(|_| reason.clone())?;
            usual.failure = Some(reason);
            Ok(usual)
        })?;
        model.generalize(self.top, &self.top.join(self.home()), &stand_ins, undo);
        Ok(model)
    }
}

/// Variables that a Compose file names together with a value for the case that nobody sets them.
fn defaults(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let found = text.split("${").skip(1).filter_map(|rest| rest.split_once('}')?.0.split_once('-'));
    let found = found.map(|(name, value)| (name.strip_suffix(':').unwrap_or(name), value));
    // In others, the hyphen is part of a message.
    found.filter(|(name, _)| name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
}

/// Variables without which Compose refuses to read a project, except for those that it has got already. Each gets a
/// value of its own, because it may be a port.
fn demanded(message: &str, known: &StandIns) -> StandIns {
    let names = message.split("required variable ").skip(1).filter_map(|rest| rest.split(' ').next());
    let new = names.filter(|name| !known.values().any(|(known, _)| known == name));
    (1..).filter(|number| !known.contains_key(number)).zip(new.map(|name| (name.to_owned(), None))).collect()
}

/// Why Compose could not tell what a project claims, or not all of it.
pub fn failure(answer: &Answer) -> Option<&String> {
    answer.as_ref().map_or_else(Some, |model| model.failure.as_ref())
}

#[derive(Serialize, Deserialize)]
struct Known {
    answer: Answer,
    /// Seconds since 1970.
    time: u64,
}

/// Asks Compose about projects. The file `cache` remembers the answers, because Compose takes longer than everything
/// else that we do for most checkouts. If `is_again`, somebody has dealt with what was wrong, and so failures do not
/// count. `undo` leads back from the settings of the checkout to those of the main one. `private` is a directory for
/// files that belong to the checkout but not to the project.
pub fn ask(projects: &mut [Project], undo: &Changes, cache: &Path, private: &Path, is_again: bool) {
    let keys: Vec<String> = projects.iter().map(|project| project.key(undo)).collect();
    let known = std::fs::read(cache).ok().and_then(|text| serde_json::from_slice(&text).ok());
    let mut known: BTreeMap<String, Known> = known.unwrap_or_default();
    let is_recent = |known: &Known| !is_again && now().saturating_sub(known.time) < RETRY;
    known.retain(|_, known| failure(&known.answer).is_none() || is_recent(known));
    let is_open = |(key, project): &(&String, &Project)| !project.files.is_empty() && !known.contains_key(*key);
    let open: BTreeMap<_, _> = keys.iter().zip(&*projects).filter(is_open).collect();
    let program = program();
    if !open.is_empty()
        && let Some(program) = &program
    {
        let new = Mutex::new(BTreeMap::new());
        par::run(4, open.into_iter().collect(), |(key, project), _| {
            let answer = project.ask(program, private, undo);
            par::lock(&new).insert(key.clone(), Known { answer, time: now() });
        });
        known.extend(new.into_inner().unwrap_or_default());
        if known.len() > REMEMBERED {
            known.retain(|key, _| keys.contains(key));
        }
        let _ = serde_json::to_vec(&known).map(|text| fsx::write_atomic(cache, &text));
    }
    // Apps have a shorter path than terminals. On a machine without Docker, there are no containers to separate.
    let is_hidden = program.is_none() && shell::home().join(".docker").is_dir();
    for (project, key) in projects.iter_mut().zip(&keys) {
        project.answer = known.get(key).map(|known| known.answer.clone());
        // Nobody starts a part alone.
        project.is_usual &= !project.model().is_some_and(|model| model.is_part);
        if is_hidden && project.answer.is_none() && !project.files.is_empty() {
            project.answer = Some(Err("docker is not in PATH".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;
    use crate::state::testing::slot;

    /// A directory with files.
    fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), files);
        dir
    }

    fn variables(text: &str) -> BTreeMap<String, String> {
        dotenv::variables(text)
    }

    /// The project at the top of a checkout.
    fn project<'a>(top: &'a Path, env: &str) -> Project<'a> {
        Project::new(top, Path::new("/code/shop"), "shop-1-1f3a", PathBuf::new(), &[], variables(env))
    }

    #[test]
    fn compose_files_are_known_by_name() {
        let ours =
            ["compose.yaml", "docker-compose.yml", "docker-compose.dev.yml", "test-compose.yaml", "docker_compose.yml"];
        assert_eq!(ours.map(is_compose_file), [true; 5]);
        let others =
            ["composer.yml", "compose.json", "docker-compose.prod.yml", "compose-staging.yaml", "deploy.compose.yml"];
        assert_eq!(others.map(is_compose_file), [false; 5]);
        assert_eq!(["docker-compose.example.yml", "compose.dist.yaml"].map(is_compose_file), [false; 2]);
    }

    #[test]
    fn project_names_have_only_characters_that_compose_allows() {
        assert_eq!(project_name("_My Shop.v2-1f3a", Path::new("infra/db")), "myshopv2-1f3a-infra-db");
    }

    #[test]
    fn usual_files_are_those_that_compose_finds_by_itself() {
        let usual = |names: &[&str]| -> Vec<String> {
            let dir = dir_with(&names.iter().map(|name| (*name, "")).collect::<Vec<_>>());
            let known: Vec<PathBuf> = names.iter().map(|name| dir.path().join(name)).collect();
            usual_files(dir.path(), &known).iter().map(|file| file_name(file)).collect()
        };
        let all = ["docker-compose.dev.yml", "docker-compose.yml", "docker-compose.override.yml"];
        assert_eq!(usual(&all), ["docker-compose.yml", "docker-compose.override.yml"]);
        // People have to name this one, but there is no doubt that they mean it.
        assert_eq!(usual(&["docker-compose.dev.yml"]), ["docker-compose.dev.yml"]);
        assert_eq!(usual(&["docker-compose.dev.yml", "docker-compose.test.yml"]), [""; 0]);
    }

    #[test]
    fn a_file_that_somebody_has_edited_is_not_ours() {
        let text = marked("{}\n");
        let dir = dir_with(&[("compose.yaml", ""), ("compose.override.yml", &text)]);
        let own = dir.path().join("compose.override.yml");
        let place = |dir: &Path| project(dir, "").place_beside();
        assert!(is_ours(&own));
        assert_eq!(place(dir.path()), Some("compose.override.yml".into()));
        std::fs::write(&own, text.replace("{}", "{\"services\": {}}")).unwrap();
        assert!(!is_ours(&own));
        assert_eq!(place(dir.path()), None);
    }

    #[test]
    fn compose_prefers_our_file_to_one_that_somebody_makes_later() {
        for main in MAIN {
            let dir = dir_with(&[(main, "")]);
            assert_eq!(project(dir.path(), "").place_beside(), Some(OVERRIDE[0].into()), "{main}");
        }
    }

    #[test]
    fn prettier_does_not_complain_about_our_file() {
        assert_eq!(marked("{}\n").lines().skip(1).collect::<Vec<_>>(), ["# prettier-ignore", "{}"]);
    }

    #[test]
    fn an_environment_file_without_our_file_is_as_the_project_has_written_it() {
        let dir = dir_with(&[("compose.yaml", ""), ("compose.override.yaml", "")]);
        for text in ["A=1\n", "COMPOSE_PATH_SEPARATOR=;\nCOMPOSE_FILE='compose.yaml;../b.yml'\n"] {
            let project = project(dir.path(), text);
            let settings = project.settings(Some(&Path::new("/x").join(project.private_name())), false);
            let ours = dotenv::set(text, FILES, &settings[1].1);
            assert!(ours.contains("compose.yaml") && ours.contains(PRIVATE), "{ours}");
            let for_direnv = dotenv::set_again(text, FILES, &settings[1].1);
            assert_eq!([without_ours(&ours), without_ours(&for_direnv), without_ours(text)], [text; 3]);
            // Somebody has added another one.
            let more = format!("{}{}c.yml\n", ours.trim_end_matches(['\'', '\n']), project.separator);
            assert!(without_ours(&more).contains("c.yml"), "{more}");
        }
    }

    #[test]
    fn a_project_consists_of_all_files_that_its_files_name() {
        let dir = dir_with(&[
            (
                "compose.yaml",
                "  # Or: other.yaml\ninclude: [infra/db.yaml]\nservices: {web: {env_file: ./web.env, image: a.b/c}}",
            ),
            ("infra/db.yaml", "services:\n  db:\n    extends: {file: '../base.yml', service: db}\n"),
            ("base.yml", "include: [compose.yaml]"),
            ("web.env", "A=1"),
            ("other.yaml", ""),
        ]);
        let project = project(dir.path(), "");
        let names: Vec<_> = project.sources.keys().map(|file| file.strip_prefix(dir.path()).unwrap()).collect();
        assert_eq!(names, ["base.yml", "compose.yaml", "infra/db.yaml", "web.env"].map(Path::new));
    }

    #[test]
    fn an_answer_holds_until_a_file_changes_that_it_depends_on() {
        let compose = "include: [db.yaml]\nservices: {web: {env_file: .env}}";
        let files = [("compose.yaml", compose), ("db.yaml", "services: {}"), (".env", "PORT=3000\n")];
        let undo = Changes { ports: BTreeMap::from([(20010, 3000)]), ..Changes::default() };
        let key = |change: &(&str, &str)| {
            let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
            write(dir.path(), &files);
            write(dir.path(), &[*change]);
            project(dir.path(), "PORT=3000").key(&undo)
        };
        let before = key(&files[0]);
        assert_eq!(key(&("other.yaml", "")), before);
        // The settings of a checkout mean the same as those of the main checkout.
        assert_eq!(key(&(".env", "PORT=20010\nCOMPOSE_PROJECT_NAME=x\n")), before);
        assert_ne!(key(&("db.yaml", "services: {db: {}}")), before);
    }

    #[test]
    fn changed_new_and_deleted_compose_files_are_noticed() {
        let dir = dir_with(&[("infra/compose.yaml", "include: [db.yaml]"), ("infra/db.yaml", ""), ("a.txt", "")]);
        let files = [dir.path().join("infra/compose.yaml"), dir.path().join("infra/db.yaml")];
        let mut slot = crate::state::Slot { path: dir.path().to_path_buf(), ..slot("shop-1") };
        slot.compose_files = state_of(with_neighbours(dir.path(), &files));
        let mut has_changed_after = |change: &dyn Fn()| {
            change();
            let answer = has_changed(&slot);
            slot.compose_files = state_of(with_neighbours(dir.path(), slot.compose_files.keys()));
            assert!(!has_changed(&slot));
            answer
        };
        assert!(!has_changed_after(&|| write(dir.path(), &[("a.txt", "x"), ("infra/other.yaml", "")])));
        assert!(has_changed_after(&|| write(dir.path(), &[("infra/db.yaml", "x")])));
        assert!(has_changed_after(&|| write(dir.path(), &[("infra/compose.override.yaml", "")])));
        assert!(has_changed_after(&|| write(dir.path(), &[("compose.yaml", "")])));
        assert!(has_changed_after(&|| std::fs::remove_file(dir.path().join("infra/db.yaml")).unwrap()));
        // Somebody has deleted ours and copies that of the main checkout.
        assert!(has_changed_after(&|| write(dir.path(), &[("infra/.env", "")])));
        // Without a Compose file, settings lead nowhere.
        let alone = dir_with(&[(".env", "")]);
        (slot.path, slot.compose_files) = (alone.path().to_path_buf(), State::new());
        assert!(!has_changed(&slot));
    }

    #[test]
    fn a_number_stands_for_every_variable_with_a_port() {
        let text =
            "a: ${WEB_PORT:-1}${PORT:-3000}${PORT-3000}${API_PORT:-1}${API_PORT:-2}${HOST:-5}${B_PORT?-3}${C_PORT";
        let dir = dir_with(&[("compose.yaml", text)]);
        let project = project(dir.path(), "WEB_PORT=4000\nADMIN_PORT=4000\nHIGH_PORT=33000\nNO_PORT=x\nSIZE=4000");
        let known: Vec<_> = project.stand_ins().into_values().collect();
        let expected = [("ADMIN_PORT", 4000), ("HIGH_PORT", 33000), ("PORT", 3000), ("WEB_PORT", 4000)];
        let mut names: Vec<_> = known.iter().map(|(name, port)| (name.as_str(), port.unwrap())).collect();
        names.sort_unstable();
        assert_eq!(names, expected);
        assert!(project.stand_ins().keys().all(|number| *number >= 1024));
    }

    #[test]
    fn variables_that_compose_demands_get_different_values() {
        let message = "error while interpolating a: required variable DB_PASSWORD is missing a value: set it\n\
                       error while interpolating b: required variable PORT is missing a value";
        let port = (2, ("PORT".to_owned(), None));
        assert_eq!(demanded(message, &StandIns::new()), [(1, ("DB_PASSWORD".into(), None)), port.clone()].into());
        assert_eq!(demanded(message, &[(1, ("DB_PASSWORD".into(), None))].into()), [port].into());
        assert!(demanded("yaml: line 1: did not find expected key", &StandIns::new()).is_empty());
    }

    #[test]
    fn programs_need_whole_paths_but_environment_files_stay_as_they_are() {
        let dir = dir_with(&[("a.yml", ""), ("b.yml", "")]);
        let project = project(dir.path(), "COMPOSE_FILE=a.yml|b.yml\nCOMPOSE_PATH_SEPARATOR=|");
        let own = Path::new("/x/agentree-compose.yaml");
        assert_eq!(project.settings(Some(own), false)[1..], [(FILES, format!("a.yml|b.yml|{}", own.display()))]);
        let whole = ["a.yml", "b.yml"].map(|name| dir.path().join(name).display().to_string()).join("|");
        let expected = [(FILES, format!("{whole}|{}", own.display())), (SEPARATOR, "|".into())];
        assert_eq!(project.settings(Some(own), true)[1..], expected);
    }

    #[test]
    fn the_name_in_the_main_checkout_is_the_one_that_compose_takes_there() {
        let name = |main: &[(&str, &str)], text: &str| {
            let (main, dir) = (dir_with(main), dir_with(&[("infra/compose.yaml", text)]));
            Project::new(dir.path(), main.path(), "x", "infra".into(), &[], BTreeMap::new()).name_in_main
        };
        let env = |text: &'static str| [("infra/.env", text)];
        assert_eq!(name(&[], ""), Some("infra".into()));
        assert_eq!(name(&env("COMPOSE_PROJECT_NAME=\n"), "name: 'My Shop' # for now\n"), Some("myshop".into()));
        assert_eq!(name(&env("COMPOSE_PROJECT_NAME=mine\n"), "name: shop\n"), Some("mine".into()));
        // Nobody but Compose knows this one.
        assert_eq!(name(&[], "name: ${NAME:-shop}\n"), None);
        // direnv gives this one to all projects.
        let for_all = [(".envrc", "export COMPOSE_PROJECT_NAME=all\n"), ("infra/.env", "COMPOSE_PROJECT_NAME=mine\n")];
        assert_eq!(name(&for_all, ""), Some("all".into()));
    }

    #[test]
    fn what_is_one_project_in_the_main_checkout_is_one_here_and_nothing_else_is() {
        let dir = dir_with(&[
            ("compose.yaml", ""),
            ("dev/a.yaml", "name: shop\n"),
            ("dev/b.yaml", "name: b\n"),
            ("dev/c.yaml", "name: c\n"),
            ("infra/compose.yaml", ""),
        ]);
        let new =
            |path: &str| Project::new(dir.path(), Path::new("/code/shop"), "x", path.into(), &[], BTreeMap::new());
        let mut projects = ["", "dev", "infra"].map(new).to_vec();
        projects.extend(["a", "b", "c"].map(|file| projects[1].of_file(&dir.path().join(format!("dev/{file}.yaml")))));
        name_all(&mut projects, "x");
        let names: Vec<&str> = projects.iter().map(|project| &*project.name).collect();
        assert_eq!(names, ["x", "x", "x-infra", "x", "x-dev", "x-c"]);
        let new_name = |in_main: &str| new_name(&projects, "x", in_main);
        assert_eq!(["shop", "infra", "other"].map(new_name), ["x", "x-infra", "x-other"]);
    }

    #[test]
    fn without_a_name_only_a_project_at_the_top_differs_between_checkouts() {
        let dir = dir_with(&[("compose.yaml", ""), ("named.yaml", "name: shop\n"), ("infra/compose.yaml", "")]);
        let has_fixed_name = |file: &str| project(dir.path(), "").of_file(&dir.path().join(file)).has_fixed_name();
        assert_eq!(["compose.yaml", "named.yaml", "infra/compose.yaml"].map(has_fixed_name), [false, true, true]);
        // Some tools give the directory of every worktree the name of the main one.
        let top = dir.path().join("shop");
        write(&top, &[("compose.yaml", "")]);
        assert!(project(&top, "").has_fixed_name());
    }
}
