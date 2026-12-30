//! The optional file `agentree.toml`.
//!
//! It is always read from the main checkout. A branch under review could otherwise make us run its
//! commands or copy files of its choice.

use crate::fsx;
use crate::path::canonical;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub const FILE: &str = "agentree.toml";

/// Settings of a repository. Everything has a default that suits most projects.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default, rename_all = "kebab-case")]
pub struct Config {
    /// Commands that run in a checkout after its files, packages, ports and databases are in place.
    pub setup: Commands,
    /// Directory for the checkouts, relative to the main checkout.
    pub dir: Option<PathBuf>,
    /// How many checkouts there may be before those are given back whose agent has ended.
    pub slots: usize,
    /// Lets different branches use the same directory one after the other.
    pub reuse_paths: bool,
    pub files: Files,
    /// Ports that the project's servers use in the main checkout, by a name for the variable.
    pub ports: BTreeMap<String, u16>,
    /// Additional variables. Ports and database names in them are replaced as in `.env` files.
    pub env: BTreeMap<String, String>,
    pub database: Vec<Database>,
    /// Ports of this machine on which databases may be created even though it is not clear whether they
    /// lead to another one.
    pub trusted_ports: Vec<u16>,
}

/// Exceptions for files that git ignores. Paths are relative to the top of the checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Files {
    /// Never copied.
    pub skip: Vec<PathBuf>,
    /// Caches besides those that we know: names, or ends of paths.
    pub cache: Vec<PathBuf>,
    /// Not copied but linked: all checkouts see the same files.
    pub share: Vec<PathBuf>,
}

impl Files {
    fn paths(&mut self) -> impl Iterator<Item = &mut PathBuf> {
        self.skip.iter_mut().chain(&mut self.cache).chain(&mut self.share)
    }
}

/// A database that agentree does not know how to copy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// Name in the main checkout.
    pub name: String,
    /// Makes a copy called `$AGENTREE_DB` of the database `$AGENTREE_DB_SOURCE`.
    pub create: String,
    /// Deletes the database `$AGENTREE_DB`.
    pub drop: String,
}

/// One command or a list of commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(from = "OneOrMany")]
pub struct Commands(pub Vec<String>);

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl From<OneOrMany> for Commands {
    fn from(value: OneOrMany) -> Self {
        Self(match value {
            OneOrMany::One(command) => vec![command],
            OneOrMany::Many(commands) => commands,
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            setup: Commands::default(),
            dir: None,
            slots: 16,
            reuse_paths: false,
            files: Files::default(),
            ports: BTreeMap::new(),
            env: BTreeMap::new(),
            database: Vec::new(),
            trusted_ports: Vec::new(),
        }
    }
}

impl Config {
    /// Reads the settings of the repository whose main checkout is `main`.
    pub fn load(main: &Path) -> Result<Self> {
        let path = main.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            text => text.with_context(|| format!("cannot read {}", path.display()))?,
        };
        let mut config = Self::parse(&text).with_context(|| format!("in {}", path.display()))?;
        config.files.paths().for_each(|path| *path = as_on_disk(main, path));
        Ok(config)
    }

    /// Stands for the settings that a checkout gets when its preparation is repeated. The others are about new checkouts, or
    /// about none in particular. If another version of agentree computes this differently, checkouts are prepared once more.
    pub fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (&self.setup, &self.ports, &self.env, &self.database, &self.trusted_ports).hash(&mut hasher);
        hasher.finish()
    }

    fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        ensure!(config.slots > 0, "slots must be at least 1");
        for path in config.files.paths() {
            let is_inside = path.components().all(|part| matches!(part, Component::Normal(_)));
            ensure!(
                is_inside && path.components().next().is_some(),
                "{} is not a path relative to the top of the repository",
                path.display()
            );
            // Without a slash at the end, with which the system would follow a link of this name.
            *path = path.components().collect();
        }
        for name in config.ports.keys() {
            let is_name = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            ensure!(is_name && !name.is_empty(), "{name:?} in [ports] is not a name for a variable");
        }
        Ok(config)
    }
}

/// A path in the main checkout with the names that the disk has. To some systems, letters of another case or an accent that
/// is written in another way mean the same file, but everywhere else, paths are compared letter by letter.
fn as_on_disk(main: &Path, path: &Path) -> PathBuf {
    let place = main.join(path);
    if !fsx::exists(&place) || canonical(&place).is_ok_and(|real| real == place) {
        return path.to_path_buf();
    }
    let mut found = PathBuf::new();
    for name in path {
        let dir = main.join(&found);
        let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        let names: Vec<OsString> = entries.map(|entry| entry.file_name()).collect();
        let is_same = |other: &&OsString| fsx::is_same(&dir.join(other), &dir.join(name));
        // A file can have several names.
        let same = names.iter().find(|other| *other == name).or_else(|| names.iter().find(is_same));
        found.push(same.map_or(name, |same| same));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_may_be_one_command_or_a_list() {
        let one = Config::parse("setup = 'make'").unwrap().setup;
        let many = Config::parse("setup = ['make']").unwrap().setup;
        assert_eq!((one, many), (Commands(vec!["make".into()]), Commands(vec!["make".into()])));
    }

    #[test]
    fn a_misspelt_key_is_an_error() {
        assert!(Config::parse("setpu = 'make'").unwrap_err().to_string().contains("setpu"));
    }

    #[test]
    fn paths_that_leave_the_repository_are_refused() {
        for path in ["../x", "/etc", ""] {
            assert!(Config::parse(&format!("files.share = ['{path}']")).is_err(), "{path}");
        }
    }

    #[test]
    fn a_slash_at_the_end_of_a_path_is_dropped() {
        let config = Config::parse("files.share = ['models/']").unwrap();
        // Two paths count as equal if they differ only in that.
        assert_eq!(config.files.share[0].as_os_str(), "models");
    }

    /// Some systems find a file also by letters of another case, or by an accent that is written in another way. To others,
    /// that is another name.
    #[test]
    fn paths_get_the_names_that_the_disk_has() {
        let dir = tempfile::tempdir().unwrap();
        let main = canonical(dir.path()).unwrap();
        let names = [
            ("Data/raw", "data/RAW"),
            #[cfg(target_os = "macos")]
            ("donne\u{301}es", "donn\u{e9}es"),
        ];
        for (name, other) in names {
            std::fs::create_dir_all(main.join(name)).unwrap();
            std::fs::write(main.join(FILE), format!("files.skip = ['{name}', '{other}', 'other']")).unwrap();
            let same = if main.join(other).exists() { name } else { other };
            assert_eq!(Config::load(&main).unwrap().files.skip, [name, same, "other"].map(PathBuf::from));
        }
    }

    #[test]
    fn only_settings_that_a_checkout_can_still_get_make_a_difference_for_it() {
        let is_other = |text| Config::parse(text).unwrap().fingerprint() != Config::default().fingerprint();
        assert!(is_other("setup = 'make'") && is_other("ports.web = 3000") && is_other("env.A = '1'"));
        assert!(!is_other("slots = 9\ndir = '../x'\nreuse-paths = true\nfiles.share = ['models']"));
    }

    #[test]
    fn a_missing_file_means_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), Config::default());
    }

    #[test]
    fn the_documented_example_is_valid() {
        let text = include_str!("../docs/agentree.example.toml");
        assert_eq!(Config::parse(text).unwrap().ports.len(), 1);
    }
}
