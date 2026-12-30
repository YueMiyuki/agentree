//! What somebody has to know who starts Compose projects in a checkout. There is one note for each project, or for all files
//! about which there is the same to say.

use super::{DANGER, Model, NAME, Project, Separation};
use crate::ui::some_of;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What an environment file says.
type Settings = BTreeMap<String, String>;

/// What Compose does as soon as the containers of the main checkout are gone. Until then, Docker refuses it.
const LATER: &str = "as soon as the containers there are gone";

/// Stands for a file that a note has named already.
const THAT_FILE: &str = "that file";

impl Project<'_> {
    /// Volumes that have the same name in every checkout, and what changes that for good, both in words. `first` stands for
    /// the first file of the project.
    fn fixed_volumes(&self, first: &str) -> Option<(String, String)> {
        let volumes: Vec<(&str, &str)> = self.model()?.fixed_volumes().collect();
        let start = self.files.first().filter(|_| !volumes.is_empty())?;
        let mut copy = "";
        let mut cures: BTreeMap<&PathBuf, Vec<String>> = BTreeMap::new();
        for (key, name) in &volumes {
            let has_it = |line: &str| line.contains("name:") && line.contains(name);
            // Otherwise the name comes from a variable.
            let file = self.compose_files().find(|file| self.sources[*file].lines().any(has_it)).unwrap_or(start);
            // With the same end, the main checkout goes on with the volume that it has.
            let end = self.name_in_main.as_ref().and_then(|main| name.strip_prefix(main.as_str()));
            if end.is_none() {
                copy = "; that gives the main checkout a new volume, too, so its data has to be copied first";
            }
            let end = end.map_or_else(|| format!("-{key}"), str::to_owned);
            cures.entry(file).or_default().push(format!("name: ${{{NAME}}}{end}"));
        }
        let cure = |(file, names): (&PathBuf, Vec<String>)| {
            format!("{} in {}", names.join(" and "), if file == start { first.to_owned() } else { self.word_for(file) })
        };
        let cures: Vec<String> = cures.into_iter().map(cure).collect();
        let names: Vec<&str> = volumes.iter().map(|(_, name)| *name).collect();
        let cure = format!("{}, every checkout has a volume of its own{copy}", cures.join(" and "));
        Some((names.join(" and "), cure))
    }

    /// What happens to the main checkout if somebody names other settings than those that give the project our name.
    fn without_settings(&self) -> Option<String> {
        let is_there = self.chosen.is_empty() && self.has_fixed_name() && self.place_beside().is_none();
        let name = &self.name;
        is_there.then(|| {
            format!("with --env-file or COMPOSE_ENV_FILES, docker compose{DANGER} unless you add --project-name {name}")
        })
    }
}

/// About a project that people start without naming files, if that is not all that they need to know. `is_found` tells
/// whether Compose finds the name of the project and our file `own` in this way. If somebody names the file, it goes past
/// ours and reads the settings `beside` that one.
pub fn about_start(
    project: &Project,
    separation: &Separation,
    own: Option<&Path>,
    is_found: bool,
    beside: &Settings,
) -> Option<String> {
    // Without an answer, nobody here uses Compose, or it cannot read the project anyway.
    project.model()?;
    let (file, place) = (project.word_for(project.files.first()?), project.place());
    let volumes = || {
        let (names, cure) = project.fixed_volumes(&file)?;
        Some(format!("docker compose{DANGER} in the volume {names} {LATER}; with {cure}"))
    };
    if !is_found {
        let is_of_main = project.name_with(beside) == project.name_in_main;
        let danger = if is_of_main { Some(format!("docker compose{DANGER}")) } else { volumes() };
        return Some(format!(
            "{}{} does not lead to what this checkout has of its own; use instead: {}",
            danger.map(|danger| format!("in {place}, {danger}; ")).unwrap_or_default(),
            project.dir.join(".env").display(),
            project.command(own)
        ));
    }
    if own.is_none() || project.place_beside().is_some() || !project.is_easily_missed(separation.has_volumes()) {
        return None;
    }
    let of_main = match volumes() {
        Some(danger) => danger,
        None if separation.has_volumes() => "it uses those of the main checkout".into(),
        None => "its ports and container names are those of the main checkout".into(),
    };
    let more = project.without_settings().map(|danger| format!("; {danger}")).unwrap_or_default();
    Some(format!(
        "without -f, docker compose in {place} uses this checkout's own volumes and ports; with -f or elsewhere, \
         {of_main}{more}"
    ))
}

/// About files that people name, and about projects that stay as they are. Those in `told` have a note already, which is true
/// for their other files as well, except for the names of volumes. `settings` returns what Compose reads for a project
/// beside its file.
pub fn about_files(projects: &[Project], told: &[&Project], settings: impl Fn(&Project) -> Settings) -> Vec<String> {
    let mut notes = Vec::new();
    // What there is to say about some files, what is better than to name them, and the files.
    let mut files: Vec<(String, String, Vec<String>)> = Vec::new();
    for project in projects {
        let (Some(answer), Some(file)) = (&project.answer, project.files.first()) else { continue };
        let (model, file) = (answer.as_ref().ok(), project.word_for(file));
        let is_told = told.iter().any(|other| other.dir == project.dir && other.name == project.name);
        if project.is_usual {
            if is_told || model.is_none() {
                continue;
            }
            notes.extend(project.without_settings());
        }
        let name = project.name_with(&settings(project));
        // Compose does not start a part without the files to which it belongs, and these decide about the name. Whoever has
        // chosen files names them nowhere else.
        let is_alone = !project.is_left && project.chosen.is_empty() && model.is_some_and(|model| !model.is_part);
        let is_of_main = is_alone && name == project.name_in_main;
        let own_name = format!("--project-name {}", project.name);
        let mut rest = match project.fixed_volumes(if project.is_left { &file } else { THAT_FILE }) {
            Some((_, cure)) if is_of_main => format!("{DANGER}; with {own_name} and {cure}"),
            Some((names, cure)) => format!("{DANGER} in the volume {names} {LATER}; with {cure}"),
            None if is_told => String::new(),
            None if is_of_main => format!("{DANGER} unless you add {own_name}"),
            // Nobody knows about a file that Compose cannot read.
            None if !project.is_usual && model.is_none_or(Model::is_tied) => {
                " can mean ports, names or data of the main checkout".into()
            }
            None => String::new(),
        };
        let is_joined = |other: &&Project| {
            is_alone && name.as_ref() == Some(&other.name) && other.name != project.name && !other.files.is_empty()
        };
        if let Some(other) = projects.iter().find(is_joined) {
            let other = project.word_for(&other.files[0]);
            let is_one = format!(" is one project with {other} here, but not in the main checkout");
            rest = if rest.is_empty() {
                format!("{is_one}; add {own_name}")
            } else {
                format!("{rest}; without {own_name}, it{is_one}")
            };
        }
        if rest.is_empty() {
            continue;
        } else if project.is_left {
            notes.push(format!("in {}, docker compose{rest}", project.place()));
        } else if let Some((_, _, files)) = files.iter_mut().find(|(known, ..)| *known == rest) {
            files.push(file);
        } else {
            let place = project.place();
            let better = format!("; without -f, docker compose in {place} uses this checkout's own volumes and ports");
            let better = if project.is_usual && is_of_main { better } else { String::new() };
            files.push((rest, better, vec![file]));
        }
    }
    notes.extend(files.into_iter().map(|(rest, better, files)| {
        let rest = if files.len() > 1 { rest.replace(THAT_FILE, "these files") } else { rest };
        format!("docker compose -f {}{rest}{better}", some_of(&files))
    }));
    notes
}
