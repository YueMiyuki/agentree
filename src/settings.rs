//! The settings of Claude Code. Some of the places that they come from can be found but not understood.

use crate::procs;
use memchr::memmem;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Where an administrator puts files with settings.
const MANAGED: &str = if cfg!(target_os = "macos") {
    "/Library/Application Support/ClaudeCode"
} else if cfg!(windows) {
    r"C:\Program Files\ClaudeCode"
} else {
    "/etc/claude-code"
};
/// Where WSL finds what an administrator of Windows has put into files.
const OF_WINDOWS: &str = "/mnt/c/Program Files/ClaudeCode";
/// Where macOS puts the settings of an organization, for everybody and in a directory for each user.
const PROFILES: &str = "/Library/Managed Preferences";

/// Where there are settings, and what they are. `None` if nobody can tell.
type Source = (PathBuf, Option<Value>);

/// Everything that is set for a session, the most important settings first.
pub struct Settings(Vec<Source>);

impl Settings {
    /// The settings of the session that has started us, if there is one. `here` is where it works at the moment, and
    /// `main` the main checkout.
    pub fn new(main: &Path, here: &Path) -> Self {
        let start = start_dir();
        let start = start.as_deref().unwrap_or(main);
        let mut found = of_organization();
        for process in procs::ancestors() {
            found.extend(from_arguments(&procs::arguments(process.pid), &[start, main]));
        }
        let mut files = [main, start, here].map(|dir| dir.join(".claude/settings.local.json")).to_vec();
        files.extend([start, here].map(|dir| dir.join(".claude/settings.json")));
        files.extend(user_dir().map(|dir| dir.join("settings.json")));
        files.dedup();
        found.extend(files.into_iter().filter_map(read));
        Self(found)
    }

    /// Those that are in a checkout itself.
    pub fn of(top: &Path) -> Self {
        let files = [".claude/settings.local.json", ".claude/settings.json"].map(|name| top.join(name));
        Self(files.into_iter().filter_map(read).collect())
    }

    /// Whether commands of the agent may run in a sandbox.
    pub fn may_have_sandbox(&self) -> bool {
        // A program that is called a policy helper computes more settings.
        let has = |settings: &Value| is_on(&settings["sandbox"]["enabled"]) || !settings["policyHelper"].is_null();
        self.0.iter().any(|(_, settings)| settings.as_ref().is_none_or(has))
    }

    /// The value that counts, given a path such as `/worktree/baseRef`.
    pub fn get(&self, path: &str) -> Option<&Value> {
        self.0.iter().find_map(|(_, settings)| settings.as_ref()?.pointer(path))
    }

    /// The first place with settings of which `wanted` is true.
    pub fn place_of(&self, wanted: impl Fn(&Value) -> bool) -> Option<&Path> {
        self.0.iter().find(|(_, settings)| settings.as_ref().is_some_and(&wanted)).map(|(place, _)| &**place)
    }
}

/// The directory in which the session was started, if it is Claude Code that has started us.
pub fn start_dir() -> Option<PathBuf> {
    dir_in("CLAUDE_PROJECT_DIR")
}

/// The directory with the settings of this user.
pub fn user_dir() -> Option<PathBuf> {
    let home = dir_in(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    dir_in("CLAUDE_CONFIG_DIR").or_else(|| Some(home?.join(".claude")))
}

/// The directory that an environment variable names.
fn dir_in(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// The text of a file with settings, without the mark for its encoding that PowerShell puts at the front.
pub fn read_text(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim_start_matches('\u{feff}').to_owned())
}

/// Reads a file with settings if there is one.
fn read(path: PathBuf) -> Option<Source> {
    match read_text(&path) {
        Ok(text) if text.trim().is_empty() => Some((path, Some(json!({})))),
        Ok(text) => Some((path, serde_json::from_str(&text).ok())),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
        Err(_) => Some((path, None)),
    }
}

/// Settings that an organization makes for its members. They come from a server of Anthropic, from the system, or in
/// files.
fn of_organization() -> Vec<Source> {
    let mut unknown: Vec<PathBuf> = user_dir().map(|dir| dir.join("remote-settings.json")).into_iter().collect();
    if cfg!(target_os = "macos") {
        let user = std::env::var_os("USER").unwrap_or_default();
        let dirs = [Path::new(PROFILES).to_path_buf(), Path::new(PROFILES).join(user)];
        unknown.extend(dirs.map(|dir| dir.join("com.anthropic.claudecode.plist")));
    }
    // We do not know the format of these. They matter only if they say something about a sandbox.
    let matters = |path: &PathBuf| {
        let has = |text: Vec<u8>| {
            ["sandbox", "policyHelper"].iter().any(|word| memmem::find(&text, word.as_bytes()).is_some())
        };
        fs::read(path).map_or_else(|error| error.kind() != ErrorKind::NotFound, has)
    };
    let mut found: Vec<Source> = unknown.into_iter().filter(matters).map(|path| (path, None)).collect();
    found.extend(for_wsl(Path::new(OF_WINDOWS)));
    found.extend(in_files(Path::new(MANAGED)));
    found
}

/// The settings of an administrator of Windows, if they say that they count in WSL as well.
fn for_wsl(dir: &Path) -> Vec<Source> {
    let found = in_files(dir);
    let says_so = |settings: &Value| is_on(&settings["wslInheritsWindowsSettings"]);
    if found.iter().any(|(_, settings)| settings.as_ref().is_none_or(says_so)) { found } else { Vec::new() }
}

/// Whether something is switched on. What an administrator has written counts as a yes unless it is clearly a no.
fn is_on(value: &Value) -> bool {
    !(value.is_null() || *value == false || *value == "false")
}

/// The settings of an administrator: one file, and any number of others that take precedence.
fn in_files(dir: &Path) -> Vec<Source> {
    let others = dir.join("managed-settings.d");
    let mut found = Vec::new();
    match fs::read_dir(&others) {
        Ok(entries) => {
            let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
            names.retain(|name| name.to_str().is_none_or(|name| name.ends_with(".json") && !name.starts_with('.')));
            // Of two files with the same setting, the later one counts.
            names.sort_by(|a, b| b.cmp(a));
            found.extend(names.iter().filter_map(|name| read(others.join(name))));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => found.push((others, None)),
    }
    found.extend(read(dir.join("managed-settings.json")));
    found
}

/// Settings that Claude Code was given when it was started with these arguments. A relative path starts in one of
/// `dirs`.
fn from_arguments(words: &[String], dirs: &[&Path]) -> Vec<Source> {
    let mut found = Vec::new();
    for (at, word) in words.iter().enumerate() {
        let next = words.get(at + 1).map_or("", |word| word);
        let (option, value) = word.split_once('=').unwrap_or((word, next));
        let place = PathBuf::from(option);
        match option {
            "--settings" | "--managed-settings" if value.trim_start().starts_with('{') => {
                found.push((place, serde_json::from_str(value).ok()));
            }
            "--settings" | "--managed-settings" => {
                let path = dirs.iter().map(|dir| dir.join(value)).find(|path| path.is_file());
                found.push(path.and_then(read).unwrap_or((place, None)));
            }
            // These are on the standard input of Claude Code, where nobody else can see them.
            "--managed-settings-in-initialize" => found.push((place, None)),
            "--initialize-fields" if value.contains("settings") => found.push((place, None)),
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::write;

    #[test]
    fn later_files_of_an_administrator_count_more() {
        let dir = tempfile::tempdir().unwrap();
        for (number, name) in ["managed-settings.json", "managed-settings.d/a.json", "managed-settings.d/b.json"]
            .into_iter()
            .chain(["managed-settings.d/.hidden.json", "managed-settings.d/b.txt"])
            .enumerate()
        {
            write(dir.path(), &[(name, &json!({ "x": number }).to_string())]);
        }
        let found = in_files(dir.path()).into_iter().map(|(_, settings)| settings.unwrap()["x"].clone());
        assert_eq!(found.collect::<Vec<Value>>(), [2, 1, 0]);
    }

    #[test]
    fn settings_of_windows_count_in_wsl_if_they_say_so() {
        let dir = tempfile::tempdir().unwrap();
        for (text, expected) in [("{}", 0), (r#"{"wslInheritsWindowsSettings": true}"#, 1), ("{", 1)] {
            write(dir.path(), &[("managed-settings.json", text)]);
            assert_eq!(for_wsl(dir.path()).len(), expected, "{text}");
        }
    }

    #[test]
    fn settings_can_be_passed_as_text_or_in_a_file() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[("a.json", r#"{"x": 1}"#)]);
        let passed = |line: &str| {
            let words: Vec<String> = line.split(' ').map(str::to_owned).collect();
            from_arguments(&words, &[Path::new("/nowhere"), dir.path()]).pop().map(|(_, settings)| settings)
        };
        for line in ["claude --settings a.json -p", "claude --settings=a.json", r#"claude --settings {"x":1} -p"#] {
            assert_eq!(passed(line), Some(Some(json!({ "x": 1 }))), "{line}");
        }
        for line in ["claude --settings missing.json", "claude --settings", "claude --initialize-fields=settings"] {
            assert_eq!(passed(line), Some(None), "{line}");
        }
        assert_eq!((passed("claude -p settings"), passed("claude --initialize-fields=tools")), (None, None));
    }

    #[test]
    fn settings_that_cannot_be_understood_may_ask_for_a_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("settings.json");
        let [off, on] = ["false", r#""true""#].map(|value| format!(r#"{{"sandbox": {{"enabled": {value}}}}}"#));
        let marked = format!("\u{feff}{off}");
        for (text, expected) in [("", false), (&*off, false), (&*marked, false), (&*on, true), ("{", true)] {
            write(dir.path(), &[("settings.json", text)]);
            let settings = Settings(read(place.clone()).into_iter().collect());
            assert_eq!(settings.may_have_sandbox(), expected, "{text}");
        }
    }
}
