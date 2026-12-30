//! A repository in a temporary directory, and the program to try out on it.

#![allow(dead_code, reason = "every test program uses another part of this")]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// How long the background process may take. A database server that is writing everything to a busy disk lets nobody drop a
/// database for half a minute.
const LIMIT: Duration = Duration::from_secs(90);

/// A repository called `shop`. Its checkouts are created next to it, and everything is deleted at the end.
pub struct Lab {
    dir: tempfile::TempDir,
    pub main: PathBuf,
}

/// What a program has printed.
#[derive(Debug)]
pub struct Said {
    pub out: String,
    pub err: String,
    pub code: i32,
}

impl Lab {
    /// Makes a repository with one commit that contains the files.
    pub fn new(files: &[(&str, &str)]) -> Self {
        let lab = Self::empty();
        lab.git(&["init", "-q", "-b", "main"]);
        write(&lab.main, files);
        lab.commit("first");
        lab
    }

    /// Makes a repository with a submodule `lib` that contains the files. The first one is that of the library.
    pub fn with_submodule(files: &[(&str, &str)]) -> (Self, Self) {
        let library = Self::new(files);
        let lab = Self::new(&[("a.txt", "")]);
        std::fs::write(lab.root().join("gitconfig"), "[protocol \"file\"]\n\tallow = always\n").unwrap();
        lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "lib"]);
        lab.commit("submodule");
        (library, lab)
    }

    /// Clones a repository.
    pub fn clone_of(repository: &Path) -> Self {
        let lab = Self::empty();
        lab.git(&["clone", "-q", "--no-hardlinks", repository.to_str().unwrap(), "."]);
        lab
    }

    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let main = real(dir.path()).join("shop");
        std::fs::create_dir(&main).unwrap();
        // See `git::advice`.
        std::fs::write(dir.path().join("gitconfig"), "[maintenance]\n\tautoDetach = false\n").unwrap();
        Self { dir, main }
    }

    /// The directory that contains the repository and its checkouts.
    pub fn root(&self) -> &Path {
        self.main.parent().unwrap()
    }

    /// A command that sees neither the user's settings nor the agent in which the tests may run.
    pub fn command(&self, program: impl AsRef<OsStr>, dir: &Path) -> Command {
        let mut command = Command::new(program);
        let settings = ["GIT_", "AGENTREE_", "CARGO_BUILD_", "CARGO_TARGET_DIR", "CLAUDE", "CODEX"];
        let ours = |name: &str| settings.iter().any(|prefix| name.starts_with(prefix));
        for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(ours)) {
            command.env_remove(name);
        }
        command
            .current_dir(dir)
            .env("AGENTREE_HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_GLOBAL", self.dir.path().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("CLAUDE_CONFIG_DIR", self.dir.path().join("claude"))
            // A shell in a terminal would write what is typed there into the history of whoever runs the tests.
            .env("HISTFILE", "")
            .envs([("GIT_AUTHOR_NAME", "A"), ("GIT_AUTHOR_EMAIL", "a@example.com")])
            .envs([("GIT_COMMITTER_NAME", "A"), ("GIT_COMMITTER_EMAIL", "a@example.com")]);
        command
    }

    pub fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let said = say(self.command("git", dir).args(args));
        assert_eq!(said.code, 0, "git {args:?}: {}{}", said.out, said.err);
        said.out.trim_end().to_owned()
    }

    pub fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.main, args)
    }

    pub fn commit_in(&self, dir: &Path, message: &str) {
        self.git_in(dir, &["add", "-A"]);
        self.git_in(dir, &["commit", "-q", "-m", message]);
    }

    pub fn commit(&self, message: &str) {
        self.commit_in(&self.main, message);
    }

    /// Runs agentree in a directory, whatever comes of it.
    pub fn agentree_in(&self, dir: &Path, args: &[&str]) -> Said {
        say(self.command(env!("CARGO_BIN_EXE_agentree"), dir).args(args))
    }

    /// Runs agentree in the main checkout. It must succeed.
    pub fn agentree(&self, args: &[&str]) -> Said {
        let said = self.agentree_in(&self.main, args);
        assert_eq!(said.code, 0, "agentree {args:?}: {}", said.err);
        said
    }

    /// Reports an event of Claude Code. Must succeed; returns what agentree prints.
    pub fn hook(&self, event: &str, cwd: &Path, more: &[(&str, &str)]) -> String {
        let mut input = serde_json::json!({ "session_id": "s", "hook_event_name": event, "cwd": cwd });
        more.iter().for_each(|(name, value)| input[*name] = (*value).into());
        let said = self.hook_with(&input, &[]);
        assert_eq!(said.code, 0, "{event}: {}", said.err);
        said.out
    }

    /// Reports that a subagent has stopped in its checkout. Returns the file with its conversation.
    pub fn stop(&self, top: &Path, id: &str) -> PathBuf {
        let conversation = self.root().join(format!("{id}.jsonl"));
        std::fs::write(&conversation, "{\"type\": \"assistant\"}\n").unwrap();
        let path = conversation.to_str().unwrap();
        self.hook("SubagentStop", top, &[("agent_id", id), ("agent_transcript_path", path)]);
        conversation
    }

    pub fn hook_with(&self, input: &Value, variables: &[(&str, &Path)]) -> Said {
        let mut command = self.command(env!("CARGO_BIN_EXE_agentree"), &self.main);
        tell(command.arg("hook").envs(variables.iter().copied()), input)
    }

    /// The checkout of a branch.
    pub fn checkout(&self, branch: &str) -> PathBuf {
        PathBuf::from(self.agentree(&["new", branch]).out.trim_end())
    }

    /// What `agentree ls --json` says.
    pub fn list(&self) -> Vec<Value> {
        serde_json::from_str(&self.agentree(&["ls", "--json"]).out).unwrap()
    }

    /// What agentree has written down about each checkout.
    pub fn slots(&self) -> Vec<Value> {
        let entries = std::fs::read_dir(self.main.join(".git/agentree/slots")).into_iter().flatten().flatten();
        // Btrfs may leave out a file that is replaced at this moment, but not the lock that belongs to it.
        let files: BTreeSet<PathBuf> = entries.map(|entry| entry.path().with_extension("json")).collect();
        files.iter().filter_map(|file| serde_json::from_slice(&std::fs::read(file).ok()?).ok()).collect()
    }

    /// Waits until the background process has done its work.
    pub fn settle(&self) {
        let start = Instant::now();
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let has = |slot: &Value, name: &str| slot[name].as_array().is_some_and(|items| !items.is_empty());
        let is_busy = |slot: &Value| {
            let is_free = slot["phase"] == "free";
            let is_moving = slot["spent"] == true || slot["phase"] == "trash" || slot["phase"] == "changing";
            let days = if is_free { 14 } else { 30 };
            let is_old = slot["used"].as_u64().unwrap() + days * 86_400 < now;
            let is_expired = is_old && (is_free || slot["phase"] == "kept");
            is_moving
                || is_expired
                || has(slot, "leftovers")
                || (is_free && (has(slot, "databases") || has(slot, "redis")))
        };
        // It may still have the lock of the last checkout, so that the next command would take another one.
        let is_there = || {
            let Ok(lock) = std::fs::File::open(self.main.join(".git/agentree/cleaning.lock")) else {
                return false;
            };
            let is_taken = matches!(lock.try_lock(), Err(TryLockError::WouldBlock));
            // A program that another test starts at this moment gets the open file, too.
            let _ = lock.unlock();
            is_taken
        };
        while self.slots().iter().any(is_busy)
            || !names_in(&self.main.join(".git/agentree/trash")).is_empty()
            || is_there()
        {
            assert!(start.elapsed() < LIMIT, "still busy: {:#?}", self.slots());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until `agentree ls` says something about what the background process could not do.
    pub fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while !self.agentree(&["ls"]).out.contains(text) {
            assert!(start.elapsed() < LIMIT, "no {text:?}: {:#?}", self.slots());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Lets an hour pass for all checkouts, and then the background process do its work.
    pub fn an_hour_later(&self) {
        self.settle();
        for mut slot in self.slots() {
            slot["used"] = (slot["used"].as_u64().unwrap() - 3600).into();
            let file = format!(".git/agentree/slots/{}.json", slot["id"].as_str().unwrap());
            write(&self.main, &[(&file, &slot.to_string())]);
        }
        // There may be one at work already, and then another one ends at once.
        for _ in 0..10 {
            self.agentree(&["tidy", self.main.to_str().unwrap()]);
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    /// Checks what must hold at any time: git and agentree agree on the checkouts, and the main checkout is
    /// as it was.
    pub fn verify(&self) {
        self.settle();
        assert_eq!(self.git(&["status", "--porcelain"]), "", "the main checkout has changed");
        self.git(&["fsck", "--no-dangling"]);
        let listed = self.git(&["worktree", "list", "--porcelain"]);
        let mut known: Vec<PathBuf> =
            listed.lines().filter_map(|line| line.strip_prefix("worktree ")).map(PathBuf::from).skip(1).collect();
        let mut ours: Vec<PathBuf> =
            self.slots().iter().map(|slot| PathBuf::from(slot["path"].as_str().unwrap())).collect();
        known.sort();
        ours.sort();
        assert_eq!(known, ours, "git and agentree disagree");
        // Git does not list what it has not finished.
        assert_eq!(names_in(&self.main.join(".git/worktrees")).len(), ours.len(), "an entry was left");
        assert!(!listed.contains("prunable"), "{listed}");
    }
}

/// Runs a command and collects what it prints.
pub fn say(command: &mut Command) -> Said {
    let said: Said = command.output().unwrap_or_else(|error| panic!("cannot run {command:?}: {error}")).into();
    // This is only shown if the test fails.
    println!("{:?} {:?}: {}\n{}", command.get_program(), command.get_args(), said.code, said.err);
    said
}

/// Runs a command that gets JSON as its input, and collects what it prints.
pub fn tell(command: &mut Command, input: &Value) -> Said {
    use std::io::Write;
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // Whoever does not read it may have ended before we write.
    let _ = child.stdin.take().unwrap().write_all(input.to_string().as_bytes());
    Said::from(child.wait_with_output().unwrap())
}

impl From<Output> for Said {
    fn from(output: Output) -> Self {
        Self {
            out: String::from_utf8_lossy(&output.stdout).into_owned(),
            err: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code().unwrap_or(-1),
        }
    }
}

/// Whether a test has to do without a program that is not installed. Nobody would notice that where tests run by
/// themselves, so it is an error there.
pub fn is_missing(program: &str) -> bool {
    let is_missing = Command::new(program).arg("--version").output().is_err();
    assert!(!is_missing || cfg!(windows) || std::env::var_os("CI").is_none(), "{program} is not installed");
    is_missing
}

/// Writes a program: a shell script, or a command file on Windows. Returns its path.
pub fn write_program(dir: &Path, name: &str, unix: &str, windows: &str) -> PathBuf {
    let path = dir.join(if cfg!(windows) { format!("{name}.cmd") } else { name.to_owned() });
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(&path, if cfg!(windows) { format!("@{windows}\r\n") } else { format!("#!/bin/sh\n{unix}\n") })
        .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// A static library with a text in it. No compiler is needed for that.
pub fn library(text: &str) -> String {
    format!("!<arch>\n{:<48}{:<10}`\n{text}\0", "shop.o/", text.len() + 1)
}

/// A database of SQLite with a text in it, as far as agentree looks at one.
pub fn database(text: &str) -> String {
    format!("SQLite format 3\0\x10\0\x01\x01{}{text}", "\0".repeat(80))
}

/// Copies a program that is to be started afterwards. Linux refuses that while anybody has the file open for writing, and
/// what other tests start at the same time has all of our files open for a moment. So another program makes the copy.
pub fn copy_program(from: &Path, to: &Path) {
    if cfg!(windows) {
        std::fs::copy(from, to).unwrap();
    } else {
        assert_eq!(say(Command::new("cp").args([from, to])).code, 0);
    }
}

/// The variable `PATH` with another directory at its front.
pub fn path_with(dir: &Path) -> std::ffi::OsString {
    let old = std::env::var_os("PATH").unwrap();
    std::env::join_paths([dir.to_path_buf()].into_iter().chain(std::env::split_paths(&old))).unwrap()
}

/// Words that run a line of text in the shell of the system.
pub fn line<'a>(unix: &'a str, windows: &'a str) -> [&'a str; 3] {
    if cfg!(windows) { ["cmd", "/c", windows] } else { ["sh", "-c", unix] }
}

pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir(to).unwrap();
    // A background process that begins only now may delete an empty directory of its own.
    for entry in std::fs::read_dir(from).into_iter().flatten().map(Result::unwrap) {
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        if let Ok(target) = std::fs::read_link(&from) {
            link(&target, &to);
        } else if from.is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(from, to).unwrap();
        }
    }
}

/// Makes a link. On Windows this needs the rights of an administrator or the developer mode.
pub fn link(target: &Path, place: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, place).unwrap();
    #[cfg(windows)]
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, place).unwrap();
    } else {
        std::os::windows::fs::symlink_file(target, place).unwrap();
    }
}

pub fn write(top: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = top.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

pub fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path.as_ref()).unwrap_or_else(|error| panic!("{}: {error}", path.as_ref().display()))
}

pub fn rename(from: &Path, to: &Path) {
    insist(|| std::fs::rename(from, to));
}

/// Deletes a directory with everything in it.
pub fn delete(dir: &Path) {
    insist(|| std::fs::remove_dir_all(dir));
}

/// Windows refuses to rename or delete a directory while git or the background process has a file open in there.
fn insist(work: impl Fn() -> std::io::Result<()>) {
    for _ in 0..100 {
        if work().is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    work().unwrap();
}

/// The names of the entries of a directory in order. None if it does not exist.
pub fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// The path without links, as agentree prints it.
pub fn real(path: &Path) -> PathBuf {
    let path = std::fs::canonicalize(path).unwrap();
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}
