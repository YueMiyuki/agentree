//! Finds repositories and runs git.

use crate::fsx::{self, Kind, Replicate};
use crate::index::{CLOCK_STEP_NS, Index};
use crate::path::{canonical, file_name, from_git, normalize, same, way};
use crate::shell::{self, quoted};
use crate::state::{Store, draft_in};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Variables that would make git work on another repository than the one we name. Git sets them
/// for hooks and aliases, from which we may have been started.
pub const LOCAL_VARIABLES: [&str; 11] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_WORK_TREE",
];

/// A repository, seen from one of its checkouts.
#[derive(Debug, Clone)]
pub struct Repo {
    /// The checkout that new environments are modelled on.
    pub main: PathBuf,
    /// The git directory shared by all checkouts.
    pub common: PathBuf,
    /// The checkout that contains the current directory.
    pub here: PathBuf,
    /// Whether code of the repository may be run in a checkout: package managers, its own commands and hooks, and the
    /// programs that the settings of a repository in the checkout name. Not if we are outside of a sandbox in which
    /// somebody else has written that code.
    pub runs_code: fn(&Path) -> bool,
}

/// The program to run for git.
///
/// On macOS, `/usr/bin/git` is a stub that looks for the real program anew each time. That takes as long as
/// git itself needs for most of what we ask.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let name = PathBuf::from("git");
        let is_stub = || {
            let dirs = std::env::var_os("PATH").unwrap_or_default();
            let first = std::env::split_paths(&dirs).map(|dir| dir.join("git")).find(|path| path.is_file());
            first.is_some_and(|path| path == Path::new("/usr/bin/git"))
        };
        if !cfg!(target_os = "macos") || std::env::var_os("DEVELOPER_DIR").is_some() || !is_stub() {
            return name;
        }
        // The same places in the same order as the stub.
        let places = [
            "/var/db/xcode_select_link",
            "/Applications/Xcode.app/Contents/Developer",
            "/Library/Developer/CommandLineTools",
        ];
        places.iter().map(|place| Path::new(place).join("usr/bin/git")).find(|path| path.is_file()).unwrap_or(name)
    })
}

/// Makes a program that we start work on the repository in its own directory.
pub fn forget_repository(command: &mut Command) {
    for name in LOCAL_VARIABLES {
        command.env_remove(name);
    }
}

/// A `git` command for the checkout with top-level directory `dir`, independent of the user's hooks and
/// terminal.
pub fn command(dir: &Path) -> Command {
    let mut command = Command::new(program());
    forget_repository(&mut command);
    if cfg!(test) {
        // The developer may have every tag signed, for example.
        command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if let Some(above) = dir.parent() {
        // If the checkout has lost its link to the repository, git would go up and work on another one:
        // the main checkout, or a home directory that is under version control.
        command.env("GIT_CEILING_DIRECTORIES", above);
    }
    command
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Paths are names, not patterns: there are files called `[id].tsx`.
        .env("GIT_LITERAL_PATHSPECS", "1")
        // Reading must not get in the way of somebody who works in the same checkout.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["-c", if cfg!(windows) { "core.hooksPath=NUL" } else { "core.hooksPath=/dev/null" }])
        // Nothing stands for false. Git before 2.36 would take the word for the name of a program.
        .args(["-c", "core.fsmonitor=", "-c", "advice.detachedHead=false"])
        .args(["-c", workers(), "-c", "submodule.recurse=false"])
        .stdin(Stdio::null());
    if cfg!(windows) {
        // The path of a checkout may be a little longer than that of the main checkout. Git would also ask
        // whether to try again when a file is in use.
        command.args(["-c", "core.longpaths=true"]).env("GIT_ASK_YESNO", "false");
    }
    command
}

/// The number of processes with which git writes files: the fastest that we measured on each system.
/// Git for Windows had bugs with more than one until version 2.56.
fn workers() -> &'static str {
    if cfg!(windows) {
        "checkout.workers=1"
    } else if cfg!(target_os = "macos") {
        "checkout.workers=4"
    } else {
        "checkout.workers=8"
    }
}

/// Runs git and returns what it printed, without the final line break.
pub fn run<I: AsRef<OsStr>>(dir: &Path, args: &[I]) -> Result<String> {
    let bytes = run_bytes(dir, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim_end_matches(['\n', '\r']).to_owned())
}

/// Runs git and returns its raw output.
pub fn run_bytes<I: AsRef<OsStr>>(dir: &Path, args: &[I]) -> Result<Vec<u8>> {
    let output = command(dir).args(args).output().context("cannot run git")?;
    Ok(check(output, args)?.stdout)
}

/// What to tell people who are about to work in several checkouts if their version of git is not safe for that.
///
/// After a commit, git 2.54 tidies up in the background even while it does so for another checkout, and one of the two
/// deletes what the other one still needs. After 300 commits in each of six checkouts, three branches were broken.
pub fn advice(dir: &Path) -> Option<String> {
    let is_affected = run(dir, &["version"]).is_ok_and(|version| version.starts_with("git version 2.54."));
    let settings = r"^(maintenance\.auto(detach)?|gc\.autodetach)$";
    let is_off =
        || run(dir, &["config", "--type=bool", "--get-regexp", settings]).is_ok_and(|all| all.contains(" false"));
    (is_affected && !is_off()).then(|| {
        "git 2.54 can lose commits when several checkouts commit at the same time. Until you have git 2.55, run this \
         once: git config maintenance.autoDetach false"
            .to_owned()
    })
}

/// Runs git on a git directory whose checkout may be missing. Returns what it printed, without the final line break.
pub fn run_at(git_dir: &Path, args: &[&str]) -> Result<String> {
    run_with(git_dir, &[], args, "")
}

/// Asks git what is in a git directory. It gets `input` on its standard input. From a repository that was cloned without
/// all objects, git would otherwise ask the server for one that is missing, and wait for the answer.
pub fn ask_at(git_dir: &Path, args: &[&str], input: &str) -> Result<String> {
    run_with(git_dir, &[("GIT_NO_LAZY_FETCH", "1")], args, input)
}

fn run_with(git_dir: &Path, variables: &[(&str, &str)], args: &[&str], input: &str) -> Result<String> {
    let mut command = command(git_dir);
    // Otherwise git would go to the checkout that the settings of a submodule name, and refuse to work if that is gone.
    command.envs([("GIT_DIR", git_dir), ("GIT_WORK_TREE", git_dir)]).envs(variables.iter().copied());
    let output = check(run_with_input(command, args, input.as_bytes())?, args);
    let output = output.with_context(|| format!("in {}", git_dir.display()))?;
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches(['\n', '\r']).to_owned())
}

/// Runs git and tells whether it succeeded.
pub fn succeeds<I: AsRef<OsStr>>(dir: &Path, args: &[I]) -> bool {
    command(dir).args(args).output().is_ok_and(|output| output.status.success())
}

fn check<I: AsRef<OsStr>>(output: Output, args: &[I]) -> Result<Output> {
    if output.status.success() {
        return Ok(output);
    }
    let shown: Vec<_> = args.iter().map(|arg| arg.as_ref().to_string_lossy()).collect();
    let message = String::from_utf8_lossy(&output.stderr);
    bail!("git {} failed: {}", shown.join(" "), message.trim())
}

/// Runs git with `input` on its standard input.
fn run_with_input<I: AsRef<OsStr>>(mut command: Command, args: &[I], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let mut stdin = child.stdin.take().context("git has no standard input")?;
    std::thread::scope(|scope| {
        // Written from another thread because git may fill the output pipe first.
        scope.spawn(move || stdin.write_all(input));
        child.wait_with_output().context("cannot run git")
    })
}

/// Runs a git command that talks to another repository. It never waits for an answer from the user.
fn run_remotely(dir: &Path, args: &[&str], limit: Duration) -> Result<String> {
    let mut command = command(dir);
    if ["GIT_SSH_COMMAND", "GIT_SSH"].iter().all(|name| std::env::var_os(name).is_none()) {
        let ssh = run(dir, &["config", "--get", "core.sshCommand"]).unwrap_or_else(|_| "ssh".into());
        command.env("GIT_SSH_COMMAND", format!("{ssh} -oBatchMode=yes"));
    }
    command.env("GIT_ASKPASS", "").env("GCM_INTERACTIVE", "never");
    command.args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]).args(args);
    let output = check(shell::output_within(&mut command, limit)?, args)?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Fetches from another repository. `args` say what.
pub fn fetch(dir: &Path, args: &[&str], limit: Duration) -> Result<()> {
    let args: Vec<&str> = ["fetch", "--quiet"].iter().chain(args).copied().collect();
    run_remotely(dir, &args, limit).map(drop)
}

/// The commits that references of another repository lead to, as lines of commit and name.
pub fn list_remote(dir: &Path, args: &[&str], limit: Duration) -> Result<String> {
    let args: Vec<&str> = ["ls-remote", "--quiet"].iter().chain(args).copied().collect();
    run_remotely(dir, &args, limit)
}

/// The commit that a name stands for.
pub fn commit_of(dir: &Path, name: &str) -> Result<String> {
    let args = ["rev-parse", "--quiet", "--verify", &format!("{name}^{{commit}}")];
    let output = command(dir).args(args).output().context("cannot run git")?;
    // It says nothing if the only problem is that there is no such commit.
    if output.status.success() || !output.stderr.is_empty() {
        return Ok(String::from_utf8_lossy(&check(output, &args)?.stdout).trim_end().to_owned());
    }
    ensure!(name != "HEAD", "the branch that is checked out has no commits yet");
    // Git does not look among the branches of other repositories.
    let pattern = format!("refs/remotes/*/{name}");
    let remote = run(dir, &["for-each-ref", "--count=1", "--format=%(refname:short)", &pattern]).unwrap_or_default();
    let hint = if remote.is_empty() { String::new() } else { format!("; there is {remote}") };
    bail!("there is no commit {name}{hint}")
}

/// Whether there is a branch of this name.
pub fn has_branch(main: &Path, name: &str) -> bool {
    succeeds(main, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")])
}

/// Deletes a branch and its settings, unless it leads to another commit than `commit` now, or somebody has checked it
/// out.
pub fn delete_branch(main: &Path, branch: &str, commit: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    let place = run(main, &["for-each-ref", "--format=%(worktreepath)", &reference]);
    // With `git branch -D`, a commit would be lost that somebody else adds at this moment. The branch may be an alias of
    // another one, which stays.
    let args = ["update-ref", "-d", "--no-deref", &reference, commit];
    let is_deleted = place.is_ok_and(|place| place.is_empty()) && succeeds(main, &args);
    if is_deleted {
        // Fails if there are none.
        succeeds(main, &["config", "--remove-section", &format!("branch.{branch}")]);
    }
    is_deleted
}

/// Runs the project's own hook for a new checkout. Git would run it before packages and settings are there. `adapt`
/// prepares a program for work in the checkout.
pub fn run_post_checkout(top: &Path, before: &str, after: &str, adapt: impl Fn(&mut Command)) -> Result<()> {
    let call = |command: &mut Command| {
        adapt(command.current_dir(top).args([before, after, "1"]));
        shell::outcome(command)
    };
    let mut command = Command::new(program());
    command.args(["hook", "run", "--ignore-missing", "post-checkout", "--"]);
    let (mut is_done, mut text) = call(&mut command).context("cannot run git")?;
    // Git before 2.36 has no such command. It says so in the language of the user, so we ask again.
    let is_unknown = || run(top, &["hook"]).is_err_and(|error| error.to_string().contains("is not a git command"));
    if !is_done && is_unknown() {
        // Git has a shell for aliases on every system, and adds the arguments. The shell in the small version for Windows
        // garbles the variable that holds the alias, and then git works neither here nor in the hook.
        let alias = concat!(
            "!unset GIT_CONFIG_PARAMETERS; hook=$(git rev-parse --git-path hooks/post-checkout); ",
            r#"[ ! -x "$hook" ] || "$hook""#
        );
        let mut command = Command::new(program());
        command.args(["-c", &format!("alias.run-hook={alias}"), "run-hook"]);
        (is_done, text) = call(&mut command).context("cannot run git")?;
    }
    ensure!(is_done, "the post-checkout hook failed\n{}", shell::last_lines(&text, 15));
    Ok(())
}

/// The git directory of the checkout with top-level directory `top`.
pub fn git_dir(top: &Path) -> Result<PathBuf> {
    let dot_git = top.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let text = fs::read_to_string(&dot_git).with_context(|| format!("cannot read {}", dot_git.display()))?;
    let target =
        text.trim_end().strip_prefix("gitdir: ").with_context(|| format!("{} is damaged", dot_git.display()))?;
    Ok(normalize(&top.join(target)))
}

/// Where the worktree is that git's entry `entry` is about, as far as git knows.
pub fn top_of(entry: &Path) -> Option<PathBuf> {
    let link = fs::read_to_string(entry.join("gitdir")).ok()?;
    normalize(&entry.join(link.trim_end())).parent().map(Path::to_path_buf)
}

/// Whether somebody has copied a worktree to `top`, and git's entry `entry` is still about the original. If the original
/// leads to another entry, the whole repository was copied.
pub fn is_copy(top: &Path, entry: &Path) -> bool {
    let is_original = |other: &Path| git_dir(other).is_ok_and(|of_other| same(&of_other, entry));
    top_of(entry).is_some_and(|other| !same(&other, top) && is_original(&other))
}

/// What a checkout has checked out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Head {
    Branch(String),
    Detached(String),
}

/// Reads HEAD of the checkout with git directory `git_dir`.
pub fn head(git_dir: &Path) -> Result<Head> {
    let path = git_dir.join("HEAD");
    let mut text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    if text.trim_end() == "ref: refs/heads/.invalid" {
        // With references in the format reftable, this file only tells old programs that there is a repository.
        let branch = run_at(git_dir, &["symbolic-ref", "--quiet", "HEAD"]).map(|name| format!("ref: {name}"));
        text = branch.or_else(|_| run_at(git_dir, &["rev-parse", "--verify", "HEAD"]))?;
    }
    let text = text.trim_end();
    Ok(match text.strip_prefix("ref: refs/heads/") {
        Some(branch) => Head::Branch(branch.to_owned()),
        None => Head::Detached(text.to_owned()),
    })
}

impl Repo {
    /// Finds the repository that contains `start`. It runs git only if the git directory is not in the main checkout.
    pub fn find(start: &Path) -> Result<Self> {
        let start = canonical(start).with_context(|| format!("cannot open {}", start.display()))?;
        let here = start
            .ancestors()
            .find(|dir| fsx::exists(&dir.join(".git")) || is_bare(dir))
            .with_context(|| format!("{} is not in a git repository", start.display()))?
            .to_path_buf();
        let own = if fsx::exists(&here.join(".git")) { git_dir(&here)? } else { here.clone() };
        ensure!(
            !is_copy(&here, &own),
            "{} is a copy of {}, and git takes it for that one.\n\
             If the main checkout was copied as well, run there first: agentree ls",
            here.display(),
            top_of(&own).unwrap_or_default().display()
        );
        let link = fs::read_to_string(own.join("commondir")).ok();
        let common = link.as_ref().map_or_else(|| own.clone(), |link| own.join(link.trim_end()));
        let common = canonical(&common).ok().with_context(|| {
            let [here, id] = [here.to_string_lossy(), file_name(&own).into()].map(|name| quoted(&name));
            format!(
                "cannot find the repository of {here}. If you have moved it, run in the main checkout: \
                 git worktree repair {here}\n\
                 If agentree has made it, and git has forgotten it, run there: agentree new {id}"
            )
        })?;
        let is_bare = is_bare(&common);
        let main = match common.parent() {
            _ if !is_bare && link.is_none() => here.clone(),
            Some(parent) if !is_bare && common.ends_with(".git") => parent.to_path_buf(),
            _ => main_elsewhere(&common, is_bare)?,
        };
        // The directory of a bare repository is no checkout, although it may have a file `.git`.
        let here = if is_bare && link.is_none() { main.clone() } else { here };
        Ok(Self { main, common, here, runs_code: |_| true })
    }

    /// Where agentree keeps what it knows about this repository.
    pub fn state_dir(&self) -> PathBuf {
        self.common.join("agentree")
    }

    /// Length of an object id in bytes.
    pub fn oid_len(&self) -> usize {
        let config = fs::read_to_string(self.common.join("config")).unwrap_or_default().to_ascii_lowercase();
        let sha256 = config
            .lines()
            .filter_map(|line| line.trim().strip_prefix("objectformat"))
            .any(|value| value.trim_start().trim_start_matches('=').trim() == "sha256");
        if sha256 { 32 } else { 20 }
    }

    /// Whether files are missing on purpose that have the mark for this in an index. Otherwise somebody has made the
    /// mark, and there may be an edit behind it.
    pub fn is_sparse(&self, index: &Index) -> bool {
        let args = ["config", "--type=bool", "--get", "core.sparseCheckout"];
        index.has_skipped_files() && run(&self.main, &args).is_ok_and(|value| value == "true")
    }

    /// Reads the index of a checkout.
    pub fn index_of(&self, checkout: &Path) -> Result<Index> {
        static COPIES: AtomicU32 = AtomicU32::new(0);
        let git_dir = git_dir(checkout)?;
        let path = git_dir.join("index");
        let original = Index::read(&path, self.oid_len())?;
        if original.is_complete() {
            return Ok(original);
        }
        // Git can turn its other formats into the simple one. We let it do that with a copy.
        let copy = format!("agentree-index-{}-{}", std::process::id(), COPIES.fetch_add(1, Ordering::Relaxed));
        let copy = git_dir.join(copy);
        fs::copy(&path, &copy).with_context(|| format!("cannot copy {}", path.display()))?;
        let settings = ["-c", "core.splitIndex=false", "-c", "core.untrackedCache=false", "-c", "index.sparse=false"];
        // Otherwise it would forget that a file is left out if there is something in its place.
        let exact = ["-c", "sparse.expectFilesOutsideOfPatterns=true"];
        let args = ["update-index", "--no-split-index", "--force-write-index"];
        let output = command(checkout).env("GIT_INDEX_FILE", &copy).args(settings).args(exact).args(args).output();
        let index = output.context("cannot run git").and_then(|output| check(output, &args));
        let index = index.and_then(|_| Index::read(&copy, self.oid_len()));
        let _ = fs::remove_file(&copy);
        index.and_then(|index| {
            ensure!(index.is_complete(), "git keeps {} in an unknown format", path.display());
            Ok(index.dated_like(&original))
        })
    }

    /// What the index of a checkout would be if `commit` were checked out there. Git has compared the files that are there
    /// with it: some of them are not what is in the commit, because it converts them, for example to other line ends.
    pub fn index_for(&self, checkout: &Path, commit: &str) -> Result<Index> {
        let dir = git_dir(checkout)?;
        let file = dir.join(format!("agentree-index-{}", std::process::id()));
        // Files that are the same in both need not be read. By its time, git knows which ones may have changed since.
        fsx::replicate(&dir.join("index"), &file, &Replicate::default())?;
        // What was written just before an index may have changed again after it, without a visible trace.
        fsx::wait_past(fsx::now(&dir)? + CLOCK_STEP_NS, &dir);
        let run = |args: &[&str]| {
            let output = command(checkout).env("GIT_INDEX_FILE", &file).args(args).output();
            output.context("cannot run git").and_then(|output| check(output, args))
        };
        let index = run(&["read-tree", "-i", "-m", commit])
            .and_then(|_| run(&["update-index", "-q", "--refresh"]))
            .and_then(|_| Index::read(&file, self.oid_len()));
        let _ = fs::remove_file(&file);
        index
    }

    /// Changes the index of a checkout in the way git does it, so that nobody else can change it meanwhile.
    ///
    /// The index must keep the time at which it is written. Most versions of git compare only whole seconds.
    /// They would not notice an edit that keeps the size of a file and happens in the second in which we end,
    /// if they did not read all files again that are not older than the index.
    pub fn change_index(&self, checkout: &Path, change: impl FnOnce(&mut Index)) -> Result<()> {
        let path = git_dir(checkout)?.join("index");
        let lock = path.with_extension("lock");
        let context = || format!("cannot change {}", path.display());
        let mut file = File::options().write(true).create_new(true).open(&lock).with_context(context)?;
        let write = || {
            let mut index = self.index_of(checkout)?;
            change(&mut index);
            file.write_all(&index.to_bytes()?)?;
            drop(file);
            fsx::rename(&lock, &path).map_err(anyhow::Error::new)
        };
        write().with_context(context).inspect_err(|_| drop(fs::remove_file(&lock)))
    }

    /// Directories in here are deleted by a background process.
    pub fn trash(&self) -> PathBuf {
        self.state_dir().join("trash")
    }

    /// Deletes something without waiting for it: a background process empties the trash. A directory goes in one step,
    /// so nobody ever takes what is left of it for somebody's work.
    pub fn throw_away(&self, place: &Path) -> Result<()> {
        let is_dir = fsx::meta(place).is_ok_and(|meta| meta.kind == Kind::Dir);
        if is_dir && self.put_into_trash(place).is_ok() { Ok(()) } else { fsx::remove(place) }
    }

    /// The same for a directory that must stay as it is if it cannot go in one step.
    pub fn put_into_trash(&self, place: &Path) -> io::Result<()> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let trash = self.trash();
        let name = format!("{}-{}-{}", file_name(place), std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        fsx::ensure_dir(&trash)?;
        fs::rename(fsx::literal(place), trash.join(name))
    }

    /// Makes git ignore paths, given relative to the top, in every checkout of this repository. Returns what the user
    /// should know if that is not possible.
    pub fn exclude(&self, paths: &[PathBuf]) -> Option<String> {
        let patterns = paths.iter().map(|path| exact_pattern(path)).collect();
        let done = self.add_rules("ignored in the main checkout, but not by every branch", patterns);
        done.err().map(|error| format!("{error:#}"))
    }

    /// Makes git ignore a link at `path`, relative to the top, in every checkout and on every branch, if that is possible.
    /// A rule such as `models/` covers only directories. Nothing changes for what the main checkout has there.
    pub fn exclude_link(&self, path: &Path) {
        let line = exact_pattern(path);
        let list = fs::read(self.exclude_list()).unwrap_or_default();
        if list.split(|b| *b == b'\n').any(|known| known == line) {
            return;
        }
        let rules = rules(&self.main, &[path.to_path_buf()]).unwrap_or_default();
        let rule = rules.first().filter(|rule| rule.is_ignored);
        // The line would also hide a file or link.
        if rule.is_none() && !fsx::meta(&self.main.join(path)).is_ok_and(|meta| meta.kind == Kind::Dir) {
            return;
        }
        // An exception also annuls the user's own rules. Where one of them covers the directory, it does so in every
        // checkout and on every branch, so that the first line alone changes nothing.
        let is_own = rule.is_some_and(|rule| !rule.is_of_repository);
        let not_for_directories = (!is_own).then(|| [b"!", &line[..], b"/"].concat());
        let lines = [line].into_iter().chain(not_for_directories).collect();
        let _ = self.add_rules("links to files of the main checkout", lines);
    }

    /// The private rules of the repository, which are not in its history.
    fn exclude_list(&self) -> PathBuf {
        self.common.join("info").join("exclude")
    }

    /// Adds lines to the private rules. A file behind a link is not changed: the user may have it for all of his
    /// repositories.
    fn add_rules(&self, reason: &str, lines: Vec<Vec<u8>>) -> Result<()> {
        let list = self.exclude_list();
        let old = fs::read(&list).unwrap_or_default();
        let known: HashSet<&[u8]> = old.split(|b| *b == b'\n').collect();
        let new: Vec<Vec<u8>> =
            lines.into_iter().filter(|line| !line.contains(&b'\n') && !known.contains(&line[..])).collect();
        if new.is_empty() {
            return Ok(());
        }
        let context = || {
            let names: Vec<_> = new.iter().map(|line| String::from_utf8_lossy(line)).collect();
            let names = names.join(", ");
            format!("git shows {names} as new unless you add that to .gitignore; {} cannot be changed", list.display())
        };
        let is_link = |path: &Path| fsx::meta(path).is_ok_and(|meta| meta.kind == Kind::Link);
        ensure!(!list.ancestors().take(2).any(is_link), "{}: it is a link", context());
        let mut text = if old.is_empty() || old.ends_with(b"\n") { Vec::new() } else { b"\n".to_vec() };
        text.extend_from_slice(format!("# agentree: {reason}\n").as_bytes());
        for line in &new {
            text.extend_from_slice(line);
            text.push(b'\n');
        }
        fs::create_dir_all(self.common.join("info")).with_context(context)?;
        // One call, so that lines of others are not torn apart.
        File::options()
            .append(true)
            .create(true)
            .open(&list)
            .and_then(|mut file| file.write_all(&text))
            .with_context(context)
    }

    /// Top-level directories of all checkouts that git knows, the main one first.
    pub fn checkouts(&self) -> Vec<PathBuf> {
        let others = entries(&self.common).filter_map(|entry| top_of(&entry)).filter(|top| !same(top, &self.main));
        std::iter::once(self.main.clone()).chain(others).collect()
    }
}

/// Git's directories for the linked worktrees of a repository.
pub fn entries(common: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(common.join("worktrees")).into_iter().flatten().flatten().map(|entry| entry.path())
}

/// A line for an ignore file that matches exactly one path.
pub fn exact_pattern(path: &Path) -> Vec<u8> {
    let mut line = b"/".to_vec();
    for byte in to_git(path) {
        if matches!(byte, b'*' | b'?' | b'[' | b'\\' | b' ') {
            line.push(b'\\');
        }
        line.push(byte);
    }
    line
}

/// Whether a directory is that of a repository without a checkout of its own.
fn is_bare(dir: &Path) -> bool {
    if !fsx::exists(&dir.join("HEAD")) {
        return false;
    }
    // With settings for single worktrees, git moves this one to the second file.
    let settings = ["config.worktree", "config"].map(|name| fs::read_to_string(dir.join(name)).unwrap_or_default());
    settings.iter().find_map(|text| says_bare(text)).unwrap_or(false)
}

/// The value of `core.bare` in the text of a settings file.
fn says_bare(text: &str) -> Option<bool> {
    let mut is_core = false;
    let mut found = None;
    for line in text.lines().map(|line| line.trim().to_ascii_lowercase()) {
        let (name, value) = line.split_once('=').unwrap_or((&line, "true"));
        if line.starts_with('[') {
            is_core = line.starts_with("[core]");
        } else if is_core && name.trim() == "bare" {
            found = Some(["true", "yes", "on", "1"].contains(&value.trim()));
        }
    }
    found
}

/// The checkout to copy from, for a repository whose git directory is not in it.
fn main_elsewhere(common: &Path, is_bare: bool) -> Result<PathBuf> {
    let setting = |name| run_at(common, &["config", "--path", name]).ok().map(|path| common.join(path));
    if let Some(top) = setting("agentree.main") {
        return canonical(&top).context("the checkout named by git config agentree.main is missing");
    }
    // Agentree tells every checkout where the main one is.
    let slots = Store::new(common.join("agentree")).all();
    let mut told = slots.iter().filter_map(|slot| slot.variables.get(shell::MAIN)).map(PathBuf::from);
    let is_main = |top: &PathBuf| {
        let dir = git_dir(top).ok().and_then(|dir| canonical(&dir).ok());
        dir.is_some_and(|dir| if is_bare { dir.starts_with(common.join("worktrees")) } else { dir == common })
    };
    let found = if is_bare {
        // It has no checkout of its own, so the worktree with its default branch serves as the model, also when somebody
        // checks out something else there later.
        let default = head(common)?;
        let is_default = |entry: &PathBuf| head(entry).is_ok_and(|head| head == default);
        told.find(is_main).or_else(|| top_of(&entries(common).find(is_default)?))
    } else {
        // The settings of a submodule lead to its files. After `git init --separate-git-dir`, git does not know where
        // they are.
        setting("core.worktree").into_iter().chain(told).find(is_main)
    };
    found.and_then(|top| canonical(&top).ok()).with_context(|| {
        let why = if is_bare {
            "this is a bare repository, and there is no worktree with its default branch"
        } else {
            "cannot tell where the main checkout is, because its git directory is somewhere else"
        };
        format!("{why}; name the checkout to copy from with: git config agentree.main <path>")
    })
}

/// Which of `paths`, relative to `top`, the ignore rules of that checkout cover.
pub fn ignored_among(top: &Path, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let listed = check_ignore(top, &[], paths)?;
    Ok(listed.split(|b| *b == 0).filter_map(|path| path.strip_prefix(b"./")).map(from_git).collect())
}

/// What the ignore rules say about a path.
struct Rule {
    path: PathBuf,
    is_ignored: bool,
    /// Whether the rule is in a file of the repository. The one for all repositories of a user may have the same name.
    is_of_repository: bool,
}

/// The rules that decide whether git ignores `paths`, relative to `top`. A path without a rule is missing.
fn rules(top: &Path, paths: &[PathBuf]) -> Result<Vec<Rule>> {
    let found = check_ignore(top, &["--verbose"], paths)?;
    // There are four words for each path: the file with the rule, the line there, the rule, and the path.
    let words: Vec<&[u8]> = found.split(|b| *b == 0).collect();
    let rule = |[file, _, rule, path]: &[&[u8]; 4]| {
        let file = from_git(file);
        Some(Rule {
            path: from_git(path.strip_prefix(b"./")?),
            is_ignored: !rule.starts_with(b"!"),
            is_of_repository: file.ends_with(".gitignore") && !file.is_absolute(),
        })
    };
    Ok(words.as_chunks().0.iter().filter_map(rule).collect())
}

/// Whether git ignores `paths`, relative to `top`. A path is missing if no rule says so, and if [`Repo::exclude`] can
/// change it.
pub fn rules_for(top: &Path, paths: &[PathBuf]) -> Result<BTreeMap<PathBuf, bool>> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    // Exceptions elsewhere are weaker than a new line in the private list.
    let is_final = |rule: &Rule| rule.is_ignored || rule.is_of_repository;
    Ok(rules(top, paths)?.into_iter().filter(is_final).map(|rule| (rule.path, rule.is_ignored)).collect())
}

/// Asks git which of `paths`, relative to `top`, its ignore rules cover, whether they are tracked or not.
fn check_ignore(top: &Path, options: &[&str], paths: &[PathBuf]) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    for path in paths {
        // Git would take a name that begins with a colon for a pattern, and this command cannot be told not to do that.
        input.extend_from_slice(b"./");
        input.extend_from_slice(&to_git(path));
        input.push(0);
    }
    let mut command = command(top);
    command.env_remove("GIT_LITERAL_PATHSPECS");
    let args = [&["check-ignore", "--stdin", "-z", "--no-index"], options].concat();
    let output = run_with_input(command, &args, &input)?;
    // Exit code 1 means that nothing is ignored.
    ensure!(
        matches!(output.status.code(), Some(0 | 1)),
        "git check-ignore failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// How git converts files when it writes them, by the rules in an index. The answer has three words for each path and
/// attribute, and the last of them is the value.
pub fn conversions(top: &Path, index: &Index, paths: &[&[u8]]) -> Result<Vec<u8>> {
    let copy = git_dir(top)?.join(format!("agentree-rules-{}", std::process::id()));
    fs::write(&copy, index.to_bytes()?).with_context(|| format!("cannot write {}", copy.display()))?;
    let mut command = command(top);
    command.env("GIT_INDEX_FILE", &copy);
    let attributes = ["text", "eol", "crlf", "ident", "filter", "working-tree-encoding"];
    let args = [&["check-attr", "--cached", "--stdin", "-z"], attributes.as_slice()].concat();
    let input: Vec<u8> = paths.iter().flat_map(|path| path.iter().chain(&[0])).copied().collect();
    let output = run_with_input(command, &args, &input);
    let _ = fs::remove_file(&copy);
    Ok(check(output?, &args)?.stdout)
}

/// Checks out a commit where there is no index yet, because git was interrupted. Files that are there stay as they are,
/// apart from those that git had only begun to write: `is_left_over` compares each with what git would write.
pub fn check_out_missing(top: &Path, commit: &str, is_left_over: fn(&Path, &Path) -> bool) -> Result<()> {
    let git_dir = git_dir(top)?;
    let draft = git_dir.join(format!("agentree-index-{}", std::process::id()));
    let originals = draft.with_extension("files");
    let git = |args: &[&str], input: &[u8]| {
        let mut command = command(top);
        command.env("GIT_INDEX_FILE", &draft);
        check(run_with_input(command, args, input)?, args).map(|output| output.stdout)
    };
    let write = || {
        git(&["read-tree", commit], b"")?;
        git(&["update-index", "-q", "--refresh"], b"")?;
        let changed = git(&["-c", "core.fileMode=false", "diff-files", "--name-only", "--diff-filter=M", "-z"], b"")?;
        fsx::ensure_dir(&originals).with_context(|| format!("cannot write to {}", git_dir.display()))?;
        // Files for which a filter of the project fails stay as well.
        let _ = git(&["--work-tree", &originals.to_string_lossy(), "checkout-index", "-z", "--stdin"], &changed);
        for path in split_paths(&changed).filter(|path| fsx::is_within(top, path)) {
            if is_left_over(&top.join(&path), &originals.join(&path)) {
                fsx::remove(&top.join(&path))?;
            }
        }
        let missing = git(&["ls-files", "--deleted", "-z"], b"")?;
        git(&["checkout-index", "--index", "--quiet", "-z", "--stdin"], &missing)?;
        git(&["update-ref", "--no-deref", "HEAD", commit], b"")?;
        // Not earlier, because this says that all files are there.
        fsx::rename(&draft, &git_dir.join("index")).with_context(|| format!("cannot write to {}", git_dir.display()))
    };
    let done = write().inspect_err(|_| drop(fsx::remove(&draft)));
    let _ = fsx::remove(&originals);
    done
}

/// A native path in git's notation.
pub fn to_git(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec()
    }
    #[cfg(windows)]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

/// The text of a file that leads git to a path.
pub fn link(before: &str, path: &Path) -> Vec<u8> {
    [before.as_bytes(), &to_git(path), b"\n"].concat()
}

/// Leads a checkout or a submodule to its git directory. The path is relative, because the whole project may be seen in
/// two places: from inside and from outside of a container.
pub fn lead(top: &Path, git_dir: &Path) -> Result<()> {
    let path = way(&canonical(top)?, &canonical(git_dir)?);
    fsx::write_by_draft(&top.join(".git"), &draft_in(git_dir)?, &link("gitdir: ", &path))
}

/// The paths in a list that git has printed with `-z`.
pub fn split_paths(output: &[u8]) -> impl Iterator<Item = PathBuf> {
    output
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| from_git(path.strip_suffix(b"/").unwrap_or(path)))
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A new repository with one commit that contains the given files.
    pub fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]).unwrap();
        write(dir.path(), files);
        commit(dir.path(), "first");
        dir
    }

    pub fn write(top: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = top.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    pub fn commit(top: &Path, message: &str) {
        run(top, &["add", "-A"]).unwrap();
        // Tests must not use the developer's identity or ask for their signing key.
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false"];
        let args: Vec<_> = identity.iter().chain(&["commit", "-q", "-m", message]).copied().collect();
        run(top, &args).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{repo, write};
    use super::*;

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(|path| from_git(path.as_bytes())).collect()
    }

    #[test]
    fn commit_of_tells_a_branch_without_commits_from_a_failure_of_git() {
        let dir = tempfile::tempdir().unwrap();
        let said = || commit_of(dir.path(), "HEAD").unwrap_err().to_string();
        assert!(said().contains("not a git repository"), "{}", said());
        run(dir.path(), &["init", "--quiet"]).unwrap();
        assert!(said().contains("has no commits yet"), "{}", said());
    }

    #[test]
    fn find_returns_the_main_checkout_from_a_subdirectory() {
        let dir = repo(&[("a/b.txt", "x")]);
        let found = Repo::find(&dir.path().join("a")).unwrap();
        assert_eq!(found.main, canonical(dir.path()).unwrap());
    }

    #[test]
    fn find_returns_the_main_checkout_from_a_linked_worktree() {
        let dir = repo(&[("a.txt", "x")]);
        let other = tempfile::tempdir().unwrap();
        let linked = other.path().join("w");
        run(dir.path(), &[OsStr::new("worktree"), OsStr::new("add"), OsStr::new("-q"), linked.as_os_str()]).unwrap();
        let found = Repo::find(&linked).unwrap();
        assert_eq!((found.main, found.here), (canonical(dir.path()).unwrap(), canonical(&linked).unwrap()));
    }

    #[test]
    fn find_uses_the_default_branch_of_a_bare_repository() {
        let dir = repo(&[("a.txt", "x")]);
        let other = tempfile::tempdir().unwrap();
        let (bare, main, side) = (other.path().join("r.git"), other.path().join("main"), other.path().join("side"));
        run(
            dir.path(),
            &[OsStr::new("clone"), OsStr::new("-q"), OsStr::new("--bare"), OsStr::new("."), bare.as_os_str()],
        )
        .unwrap();
        run(
            &bare,
            &[OsStr::new("worktree"), OsStr::new("add"), OsStr::new("-q"), main.as_os_str(), OsStr::new("main")],
        )
        .unwrap();
        run(&bare, &[OsStr::new("worktree"), OsStr::new("add"), OsStr::new("-q"), side.as_os_str()]).unwrap();
        assert_eq!(Repo::find(&side).unwrap().main, canonical(&main).unwrap());
    }

    #[test]
    fn exclude_ignores_exactly_the_given_paths() {
        let dir = repo(&[("a.txt", "x")]);
        let files = ["b [1].txt", "b 1.txt", "x/.env", ".env"];
        write(dir.path(), &files.map(|path| (path, "")));
        let found = Repo::find(dir.path()).unwrap();
        assert_eq!(found.exclude(&paths(&["b [1].txt", ".env"])), None);
        assert_eq!(found.exclude(&paths(&[".env"])), None);
        assert_eq!(
            ignored_among(dir.path(), &paths(&files)).unwrap(),
            paths(&["b [1].txt", ".env"]).into_iter().collect()
        );
        let list = fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert_eq!(list.lines().filter(|line| *line == "/.env").count(), 1);
    }

    #[test]
    fn exclude_link_changes_nothing_for_a_directory() {
        for list in [".gitignore", ".git/info/exclude", "own/.gitignore", "nowhere"] {
            let dir = repo(&[("a.txt", "x")]);
            let top = dir.path();
            run(top, &["config", "core.excludesFile", top.join("own/.gitignore").to_str().unwrap()]).unwrap();
            write(top, &[(list, "models/\n"), ("models/a", "")]);
            let is_ignored = || !ignored_among(top, &paths(&["models"])).unwrap().is_empty();
            let before = is_ignored();
            Repo::find(top).unwrap().exclude_link(Path::new("models"));
            assert_eq!(is_ignored(), before, "{list}");
            fs::remove_dir_all(top.join("models")).unwrap();
            // For git, a file and a link are the same in this respect.
            write(top, &[("models", "")]);
            assert!(is_ignored(), "{list}");
        }
    }

    #[test]
    fn ignored_among_takes_names_literally() {
        let dir = repo(&[(".gitignore", "*.log\n")]);
        let names = paths(&[":(x).log", ":!y.log", "z.txt"]);
        assert_eq!(ignored_among(dir.path(), &names).unwrap(), names[..2].iter().cloned().collect());
    }

    #[test]
    fn an_exception_of_the_project_is_stronger_than_the_private_list() {
        let dir = repo(&[(".gitignore", "*.log\n!a.log\n"), ("sub/.gitignore", "!*\n")]);
        write(dir.path(), &[(".git/info/exclude", "*.txt\n!b.txt\n")]);
        let names = paths(&["a.log", "b.log", "a.txt", "b.txt", "c", "sub/x.txt"]);
        let known = [("a.log", false), ("b.log", true), ("a.txt", true), ("sub/x.txt", false)];
        assert_eq!(rules_for(dir.path(), &names).unwrap(), known.map(|(path, is)| (path.into(), is)).into());
        assert_eq!(Repo::find(dir.path()).unwrap().exclude(&names), None);
        let ignored = ignored_among(dir.path(), &names).unwrap();
        let shown: Vec<PathBuf> = names.into_iter().filter(|path| !ignored.contains(path)).collect();
        assert_eq!(shown, paths(&["a.log", "sub/x.txt"]));
    }

    #[cfg(unix)]
    #[test]
    fn run_post_checkout_reports_what_the_hook_says() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo(&[("a.txt", "x")]);
        let adapt = |command: &mut Command| {
            assert!(command.get_current_dir().is_some(), "nobody can tell the hook where it is");
            forget_repository(command);
        };
        run_post_checkout(dir.path(), "1", "2", adapt).unwrap();
        let hook = dir.path().join(".git/hooks/post-checkout");
        fs::write(&hook, "#!/bin/sh\necho got $1 $2 $3; exit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let error = run_post_checkout(dir.path(), "1", "2", adapt).unwrap_err();
        assert!(error.to_string().contains("got 1 2 1"), "{error}");
    }

    #[test]
    fn a_checkout_without_its_link_is_not_taken_for_the_repository_around_it() {
        let dir = repo(&[("a.txt", "x")]);
        write(dir.path(), &[("inside/b.txt", "")]);
        assert!(run(&dir.path().join("inside"), &["status"]).is_err());
    }

    #[test]
    fn a_branch_is_deleted_together_with_its_settings() {
        let dir = repo(&[("a.txt", "one")]);
        run(dir.path(), &["branch", "x"]).unwrap();
        run(dir.path(), &["config", "branch.x.description", "to try something"]).unwrap();
        assert!(delete_branch(dir.path(), "x", &commit_of(dir.path(), "HEAD").unwrap()));
        assert!(!has_branch(dir.path(), "x") && run(dir.path(), &["config", "branch.x.description"]).is_err());
    }
}
