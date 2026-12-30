//! The command line.

use crate::path::{canonical, file_name};
use crate::pool::{self, Pool, Request, Wish};
use crate::shell::quoted;
use crate::state::{Holder, Slot, Store};
use crate::{agents, containers, deps, hooks, inherit, ports, prescan, procs, shell, ui};
use anyhow::{Context, Result, anyhow, bail, ensure};
use lexopt::prelude::*;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

const HELP: &str = "\
Gives every branch or coding agent its own checkout, with packages, build cache, database and ports.

  agentree run <branch> [-- <command>...]  run a command in the checkout of a branch, by default a shell
  agentree new <branch>                    make the checkout and print its path
  agentree ls                              list checkouts
  agentree rm <branch>...                  give checkouts back; uncommitted work is kept for 30 days
  agentree url [<branch>]                  print the address of its server
  agentree env                             print the variables of this checkout: eval \"$(agentree env)\"
  agentree adopt [<path>]                  bring a checkout up to date, or prepare a worktree of another tool
  agentree init                            let Claude Code use agentree for its worktrees

A branch that does not exist is made. Asking for the same branch again gives the same checkout.
Instead of a branch, you can give the name of its directory, such as shop-2.
The databases and Docker volumes of a checkout are deleted together with it, whatever is in them.

Options of run and new:
  --from <commit>  where a new branch starts; by default at the commit that is checked out here
  --detach         check out a commit, tag or branch without being on a branch
  --fresh          make a new directory instead of taking one that another branch has used
  --rm             (run) give the checkout back when the command has ended
Options of new, ls and adopt:
  --json           print details for programs
Options of rm:
  --force          give back a checkout that somebody works in, without disturbing them
  --purge          delete it with everything in it, also uncommitted work, or one that is unused
  --purge --force  the same while somebody works there, also with commits in submodules that cannot be saved
Options of env:
  --fish           for fish: agentree env --fish | source
  --powershell     for PowerShell: agentree env --powershell | Out-String | Invoke-Expression
Options of init:
  --global         in all repositories, not only in this one
  --remove         undo it

Settings are read from agentree.toml in the main checkout. None are needed.
";

/// The checkout can be used, but something in it did not work.
const INCOMPLETE: u8 = 3;

/// A mistake in how agentree was called.
#[derive(Debug)]
struct Usage(String);

impl std::fmt::Display for Usage {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}\nTo see how agentree is used: agentree --help", self.0)
    }
}

impl std::error::Error for Usage {}

impl From<lexopt::Error> for Usage {
    fn from(error: lexopt::Error) -> Self {
        Self(error.to_string())
    }
}

/// Everything that can stand after the name of a command.
#[derive(Debug, Default)]
struct Args {
    names: Vec<String>,
    /// What comes after `--`.
    command: Vec<OsString>,
    from: Option<String>,
    flags: Vec<String>,
    /// Whether `--` and a command may follow.
    takes_command: bool,
}

impl Args {
    /// Reads the rest of the command line. `allowed` are the options that the command knows.
    fn read(parser: &mut lexopt::Parser, allowed: &[&str]) -> Result<Self, Usage> {
        let mut args = Self { takes_command: allowed.contains(&"--"), ..Self::default() };
        loop {
            // Everything after two dashes belongs to the command that we are to run.
            if let Some(mut raw) = parser.try_raw_args()
                && raw.next_if(|next| next == "--").is_some()
            {
                ensure_usage(args.takes_command, "this command does not run other commands")?;
                args.command = raw.collect();
                return Ok(args);
            }
            let Some(word) = parser.next()? else {
                return Ok(args);
            };
            match word {
                Long("from") if allowed.contains(&"from") => args.from = Some(parser.value()?.string()?),
                Long(flag) if allowed.contains(&flag) => args.flags.push(flag.to_owned()),
                Value(name) => args.names.push(name.string()?),
                other => return Err(other.unexpected().into()),
            }
        }
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|known| known == flag)
    }

    /// The only name that was given.
    fn name(&self) -> Result<&str, Usage> {
        match &self.names[..] {
            [name] => Ok(name),
            [] => Err(Usage("which branch?".into())),
            [_, more, ..] if self.takes_command => {
                Err(Usage(format!("unexpected argument {more:?}; put a command after --")))
            }
            [_, more, ..] => Err(Usage(format!("unexpected argument {more:?}"))),
        }
    }
}

fn ensure_usage(condition: bool, message: &str) -> Result<(), Usage> {
    if condition { Ok(()) } else { Err(Usage(message.into())) }
}

/// Runs agentree and returns its exit code.
pub fn main() -> ExitCode {
    #[cfg(windows)]
    shell::withhold_streams();
    match run() {
        Ok(code) => code,
        Err(error) => {
            complain(&error);
            ExitCode::from(if error.is::<Usage>() { 2 } else { 1 })
        }
    }
}

fn complain(error: &anyhow::Error) {
    say(&format!("agentree: {error:#}\n{}", hint(error)));
}

/// Prints a message for people. It does not matter if nobody listens.
fn say(text: &str) {
    let _ = std::io::stderr().write_all(text.as_bytes());
}

/// Prints a result. A closed pipe, as in `agentree ls | head -1`, is not an error.
fn print(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Explains errors that come from the sandbox of an agent.
fn hint(error: &anyhow::Error) -> String {
    let is_refused = |cause: &(dyn std::error::Error + 'static)| {
        let kind = cause.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
        matches!(kind, Some(std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem))
    };
    let sandbox = ["CODEX_SANDBOX", "SANDBOX_RUNTIME"].into_iter().find(|name| std::env::var_os(name).is_some());
    if !error.chain().any(is_refused) || sandbox.is_none() {
        return String::new();
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    format!(
        "This shell is in a sandbox that may not change the repository. Run it in a normal terminal: agentree {}\n",
        args.join(" ")
    )
}

/// The current directory, written like the paths of checkouts. On Windows, a program gets it as somebody has typed it.
fn here() -> Result<PathBuf> {
    let here = std::env::current_dir().and_then(|dir| canonical(&dir));
    here.context("the current directory no longer exists; go to another one")
}

/// Whether somebody asks for help. What comes after two dashes is meant for another program.
fn asks_for_help(mut args: impl Iterator<Item = OsString>) -> bool {
    args.by_ref().take_while(|arg| arg != "--").any(|arg| arg == "--help" || arg == "-h")
}

fn run() -> Result<ExitCode> {
    let start = Instant::now();
    if asks_for_help(std::env::args_os().skip(1)) {
        print(HELP);
        return Ok(ExitCode::SUCCESS);
    }
    let mut parser = lexopt::Parser::from_env();
    let command = match parser.next().map_err(Usage::from)? {
        Some(Value(name)) => name.string().map_err(Usage::from)?,
        Some(Long("version") | Short('V')) => {
            print(concat!("agentree ", env!("CARGO_PKG_VERSION"), "\n"));
            return Ok(ExitCode::SUCCESS);
        }
        None => {
            print(HELP);
            return Ok(ExitCode::SUCCESS);
        }
        Some(other) => return Err(Usage::from(other.unexpected()).into()),
    };
    let mut args = |allowed: &[&str]| Args::read(&mut parser, allowed);
    match command.as_str() {
        "new" => {
            let args = args(&["from", "detach", "fresh", "json"])?;
            new(&args, start)
        }
        "run" => {
            let args = args(&["from", "detach", "fresh", "rm", "--"])?;
            run_in(&args, start)
        }
        "ls" | "list" => {
            let args = args(&["json"])?;
            ensure_usage(args.names.is_empty(), "ls takes no names; it lists all checkouts")?;
            let pool = Pool::open(&here()?)?;
            if args.has("json") {
                let (free, used) = ui::free_and_used(&pool);
                let shown: Vec<_> = used.iter().chain(&free).map(|slot| ui::json(&pool, slot, None)).collect();
                print(&format!("{}\n", serde_json::to_string_pretty(&shown)?));
            } else {
                print(&ui::list(&pool));
            }
            Ok(ExitCode::SUCCESS)
        }
        "rm" | "remove" => {
            let args = args(&["force", "purge"])?;
            ensure_usage(!args.names.is_empty(), "which branch?")?;
            let pool = Pool::open(&here()?)?;
            let mut code = ExitCode::SUCCESS;
            for name in &args.names {
                if let Err(error) = remove(&pool, name, args.has("force"), args.has("purge")) {
                    complain(&error);
                    code = ExitCode::FAILURE;
                }
            }
            Ok(code)
        }
        "url" => {
            let args = args(&[])?;
            let (store, slot) = if args.names.is_empty() {
                pool::containing(&here()?)?.context("this is not a checkout of agentree")?
            } else {
                let pool = Pool::open(&here()?)?;
                let slot = find(&pool, args.name()?)?;
                (pool.store, slot)
            };
            ensure_ports(&store, &slot)?;
            say(&ui::about_url(&slot));
            print(&format!("{}\n", ui::url(&slot)));
            Ok(ExitCode::SUCCESS)
        }
        "env" => {
            let args = args(&["fish", "powershell"])?;
            ensure_usage(args.names.is_empty(), "env takes no names; it is for the checkout that you are in")?;
            let syntax = match () {
                () if args.has("fish") => Syntax::Fish,
                () if args.has("powershell") => Syntax::PowerShell,
                () => Syntax::Posix,
            };
            // It can stand in the settings of a shell, which can start anywhere.
            let found = here().map_or(Ok(None), |dir| pool::containing(&dir))?;
            let id = found.as_ref().map(|(_, slot)| quoted(&slot.id)).unwrap_or_default();
            if let Some(Err(error)) = found.as_ref().map(|(store, slot)| ensure_ports(store, slot)) {
                complain(&error);
            }
            let (changes, unplanned) = inherit::changes_in(found);
            if !unplanned.is_empty() {
                let names = unplanned.into_iter().collect::<Vec<_>>().join(", ");
                complain(&anyhow!(
                    "{id} is not prepared for new addresses in its files, which may be those of the main checkout. \
                     agentree env does not pass them on: {names}. To prepare it: agentree new {id}"
                ));
            }
            print(&syntax.commands(&changes));
            Ok(ExitCode::SUCCESS)
        }
        "adopt" => {
            let args = args(&["json"])?;
            let place = match &args.names[..] {
                [] => here()?,
                _ => PathBuf::from(args.name()?),
            };
            let pool = Pool::open(&place)?;
            let given = pool.adopt(&pool.repo.here, agents::current())?;
            finish(&pool, &Wish::default(), &given, args.has("json"), start)
        }
        "init" => {
            let args = args(&["global", "remove"])?;
            ensure_usage(args.names.is_empty(), "init takes no names")?;
            print(&hooks::install(&Pool::open(&here()?)?, args.has("global"), args.has("remove"))?);
            Ok(ExitCode::SUCCESS)
        }
        // For our own use, and for the hooks of agents.
        "hook" => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).context("cannot read the description of the event")?;
            print(&hooks::handle(&input)?);
            Ok(ExitCode::SUCCESS)
        }
        "prescan" => {
            let args = args(&[])?;
            prescan::run(Path::new(args.name()?)).map(|()| ExitCode::SUCCESS)
        }
        "tidy" => {
            let args = args(&["no-code"])?;
            let mut pool = Pool::open(Path::new(args.name()?))?;
            if args.has("no-code") {
                pool.repo.runs_code = |_| false;
            }
            pool.tidy().map(|()| ExitCode::SUCCESS)
        }
        "halt" => containers::stop(&args(&[])?.names).map(|()| ExitCode::SUCCESS),
        "help" => {
            print(HELP);
            Ok(ExitCode::SUCCESS)
        }
        other => Err(Usage(format!("there is no command {other:?}")).into()),
    }
}

fn wish(args: &Args) -> Result<Wish<'_>, Usage> {
    Ok(Wish {
        name: args.name()?,
        from: args.from.as_deref(),
        is_detached: args.has("detach"),
        is_fresh: args.has("fresh"),
        holder: agents::current(),
        ..Wish::default()
    })
}

fn new(args: &Args, start: Instant) -> Result<ExitCode> {
    let wish = wish(args)?;
    let pool = Pool::open(&here()?)?;
    let given = pool.acquire(&wish)?;
    finish(&pool, &wish, &given, args.has("json"), start)
}

/// Prints where the checkout is and what there is to know about it.
fn finish(pool: &Pool, wish: &Wish, given: &crate::pool::Given, as_json: bool, start: Instant) -> Result<ExitCode> {
    if as_json {
        print(&format!("{}\n", serde_json::to_string_pretty(&ui::json(pool, &given.slot, Some(&given.report)))?));
    } else {
        say(&ui::given(pool, wish, given, start.elapsed()));
        print(&format!("{}\n", given.slot.path.display()));
    }
    Ok(if given.report.problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::from(INCOMPLETE) })
}

/// Fails if a checkout has no ports of its own, because it was copied or because somebody else has them.
fn ensure_ports(store: &Store, slot: &Slot) -> Result<()> {
    let (has_ports, id) = (ports::seem_ours(slot.base_port, &store.file(&slot.id)), quoted(&slot.id));
    ensure!(has_ports, "{id} has no ports of its own. To give it some: agentree new {id}");
    Ok(())
}

/// The checkout that somebody means. Who works in it may have switched to another branch since it was made for this one.
fn find(pool: &Pool, name: &str) -> Result<Slot> {
    let slot = pool.find(name).or_else(|| pool.given_to(name));
    slot.with_context(|| format!("{name} has no checkout; to see all of them: agentree ls"))
}

/// Gives a checkout back, or deletes it.
fn remove(pool: &Pool, name: &str, force: bool, purge: bool) -> Result<()> {
    let unused = pool.unused(name);
    let slot = match (find(pool, name), &unused) {
        (Err(_), Some(Slot { id, path, .. })) => {
            let (word, place) = (quoted(id), path.display());
            if purge {
                pool.delete_unused(id)?;
                say(&format!("{id}: deleted {place}\n"));
            } else {
                say(&format!("{id} is unused already; to delete it: agentree rm --purge {word}\n"));
            }
            return Ok(());
        }
        (found, _) => found?,
    };
    let request = if force { Request::Forced } else { Request::Plain };
    if !purge {
        say(&ui::released(pool, &pool.release(&slot.id, request)?));
        return Ok(());
    }
    // Nothing brings it back, so it must be clear which one is meant.
    let way = |slot: &Slot| format!("\nagentree rm --purge {}", quoted(&slot.path.to_string_lossy()));
    match &pool.meant_by(name).into_iter().chain(unused).collect::<Vec<_>>()[..] {
        [only] if only.id == slot.id => {}
        [] | [_] => {
            bail!("in the checkout of {name}, {} is checked out now. To delete it:{}", pool.name_of(&slot), way(&slot))
        }
        several => bail!(
            "there are several checkouts of {name}. To delete one of them:{}",
            several.iter().map(way).collect::<String>()
        ),
    }
    say(&ui::deleted(&pool.purge(&slot.id, request)?));
    Ok(())
}

/// Runs a command in the checkout of a branch.
fn run_in(args: &Args, start: Instant) -> Result<ExitCode> {
    let words = if args.command.is_empty() { vec![default_shell()] } else { args.command.clone() };
    let program = words.first().context("no command")?;
    let own = procs::find(std::process::id());
    let name = file_name(Path::new(program));
    let wish = Wish { run: own.map(|own| Holder { pid: own.pid, started: own.started, name }), ..wish(args)? };
    let from = here()?;
    let pool = Pool::open(&from)?;
    let given = pool.acquire(&wish)?;
    say(&ui::given(&pool, &wish, &given, start.elapsed()));

    let slot = &given.slot;
    // In the same place of the checkout as here, if it exists there.
    let inside = from.strip_prefix(&pool.repo.here).map(|path| slot.path.join(path)).ok().filter(|dir| dir.is_dir());
    let prepare = |program: &OsStr| {
        let mut command = Command::new(program);
        command.args(&words[1..]).current_dir(inside.as_ref().unwrap_or(&slot.path));
        let left_out = inherit::adapt(&mut command, &pool.repo, &pool.store, Some(slot));
        (command, left_out)
    };
    let (mut command, left_out) = prepare(program);
    if cfg!(windows) {
        (command, _) = prepare(deps::program_of(&command).as_os_str());
    }
    say(&ui::left_out(&pool, slot, &left_out));
    let context = || format!("cannot run {}", program.to_string_lossy());

    #[cfg(unix)]
    if !args.has("rm") {
        // Takes the place of this process, so that signals and the terminal work as if we were not there.
        let error = std::os::unix::process::CommandExt::exec(&mut command);
        return Err(error).with_context(context);
    }
    let status = shell::supervise(&mut command);
    if args.has("rm") {
        // Whoever has started the command wants to know what became of it, and not of its checkout.
        match pool.release(&slot.id, Request::Plain) {
            Ok(released) => say(&ui::released(&pool, &released)),
            Err(error) => complain(&error),
        }
    }
    let status = status.with_context(context)?;
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status).map(|signal| 128 + signal);
    #[cfg(windows)]
    let signal = None;
    let code = status.code().or(signal).unwrap_or(1);
    Ok(u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from))
}

/// The shell that the user works with.
fn default_shell() -> OsString {
    if cfg!(windows) {
        let known = ["pwsh.exe", "powershell.exe", "bash.exe", "nu.exe", "cmd.exe"];
        let ancestors = crate::procs::ancestors();
        let parent = ancestors.iter().find(|process| known.iter().any(|name| process.name.eq_ignore_ascii_case(name)));
        let program = parent.and_then(|process| crate::procs::program(process.pid)).map(PathBuf::into_os_string);
        // What has started us in Git Bash is gone already, but the shell says where its program is.
        let of_git = || std::env::var_os("SHELL").filter(|shell| Path::new(shell).is_file());
        return program.or_else(of_git).or_else(|| std::env::var_os("COMSPEC")).unwrap_or_else(|| "cmd.exe".into());
    }
    std::env::var_os("SHELL").filter(|shell| !shell.is_empty()).unwrap_or_else(|| "/bin/sh".into())
}

/// How a shell wants assignments to be written.
#[derive(Debug, Clone, Copy)]
enum Syntax {
    Posix,
    Fish,
    PowerShell,
}

impl Syntax {
    /// A command that sets a variable to a value, whatever that contains.
    fn assign(self, name: &str, value: &str) -> String {
        match self {
            Self::Posix => format!("export {name}='{}'\n", value.replace('\'', "'\\''")),
            Self::Fish => {
                format!("set -gx {name} '{}'\n", value.replace('\\', "\\\\").replace('\'', "\\'"))
            }
            Self::PowerShell => {
                // PowerShell reads our output line by line and with the code page of the console, in which other characters
                // get lost. It takes some of them for quotation marks.
                let write = |text: String, unit: u16| match u8::try_from(unit) {
                    Ok(b'\'') => text + "''",
                    Ok(byte @ b' '..=b'~') => text + &char::from(byte).to_string(),
                    _ => text + &format!("'+[char]{unit}+'"),
                };
                format!("$env:{name} = '{}'\n", value.encode_utf16().fold(String::new(), write))
            }
        }
    }

    /// A command that removes a variable.
    fn remove(self, name: &str) -> String {
        match self {
            Self::Posix => format!("unset {name}\n"),
            Self::Fish => format!("set -e {name}\n"),
            Self::PowerShell => format!("Remove-Item Env:{name}\n"),
        }
    }

    /// Commands that change variables. Those without a value have to go.
    fn commands(self, changes: &BTreeMap<String, Option<String>>) -> String {
        // Bash exports functions as variables with other names, and in files there are some such as `server.port`. A shell
        // that is told to set one of them may not get to the variables that follow.
        let is_known = |name: &str| {
            let is_first_right = name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic());
            is_first_right && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
        };
        let is_translated =
            |name: &str| cfg!(windows) && matches!(self, Self::Posix | Self::Fish) && name.eq_ignore_ascii_case("PATH");
        let command = |(name, value): (&String, &Option<String>)| match value {
            Some(value) if is_translated(name) => self.assign("PATH", &unix_path(value)),
            Some(value) => self.assign(name, value),
            None => self.remove(name),
        };
        let commands: String = changes.iter().filter(|(name, _)| is_known(name)).map(command).collect();
        // It reports an error if it has to evaluate an empty text.
        let is_refused = commands.is_empty() && matches!(self, Self::PowerShell);
        if is_refused { "\n".to_owned() } else { commands }
    }
}

/// The variable `PATH` of Windows as Bash wants it. The shell that comes with git separates it at colons, and translates it
/// back for the programs of Windows.
fn unix_path(value: &str) -> String {
    let convert = |path: &str| {
        let path = path.trim_matches('"').replace('\\', "/");
        match path.split_once(':') {
            Some((drive, rest)) => format!("/{}{rest}", drive.to_ascii_lowercase()),
            None => path,
        }
    };
    value.split(';').filter(|path| !path.is_empty()).map(convert).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(words: &[&str], allowed: &[&str]) -> Result<Args, Usage> {
        Args::read(&mut lexopt::Parser::from_args(words), allowed)
    }

    fn helps(words: &[&str]) -> bool {
        asks_for_help(words.iter().map(OsString::from))
    }

    #[test]
    fn everything_after_two_dashes_belongs_to_the_command() {
        let args = read(&["fix", "--from", "main", "--", "npm", "test", "--fresh", "--"], &["from", "fresh", "--"]);
        let args = args.unwrap();
        assert_eq!((args.name().unwrap(), args.from.as_deref()), ("fix", Some("main")));
        assert_eq!(args.command, ["npm", "test", "--fresh", "--"]);
        assert!(!args.has("fresh"));
    }

    #[test]
    fn a_command_without_two_dashes_is_refused_with_a_hint() {
        let error = read(&["fix", "npm", "test"], &["--"]).unwrap().name().unwrap_err();
        assert!(error.0.contains("put a command after --"), "{error}");
    }

    #[test]
    fn options_of_other_commands_are_refused() {
        assert!(read(&["fix", "--purge"], &["force"]).is_err());
        assert!(read(&["fix", "--", "ls"], &["force"]).is_err());
    }

    #[test]
    fn help_can_be_asked_for_after_a_command() {
        assert!(helps(&["--help"]) && helps(&["new", "-h"]) && helps(&["run", "fix", "--help"]));
    }

    #[test]
    fn a_question_to_another_program_is_not_for_us() {
        assert!(!helps(&["run", "fix", "--", "npm", "--help"]) && !helps(&["new", "help"]));
    }

    /// All characters that can have a meaning for a shell, and those that PowerShell takes for quotation marks.
    fn all_characters() -> String {
        (1..128_u8).map(char::from).chain("\u{85}\u{2018}\u{2019}\u{201a}\u{201b}\u{201c}\u{2028}'".chars()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_reads_every_character_of_a_value() {
        let line = Syntax::Posix.assign("A", &all_characters()) + "printf %s \"$A\"";
        let output = std::process::Command::new("sh").args(["-c", &line]).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), all_characters());
    }

    /// Reads as fish does: between quotation marks, only two characters have a meaning.
    #[test]
    fn fish_reads_every_character_of_a_value() {
        let line = Syntax::Fish.assign("A", &all_characters());
        let mut text = line.strip_prefix("set -gx A '").unwrap().strip_suffix("'\n").unwrap().chars();
        let mut found = String::new();
        while let Some(c) = text.next() {
            assert_ne!(c, '\'', "{line}");
            found.push(if c == '\\' { text.next().unwrap() } else { c });
        }
        assert_eq!(found, all_characters());
    }

    /// Reads as PowerShell does: between quotation marks, two more of them stand for one.
    #[test]
    fn powershell_reads_every_character_of_a_value() {
        let line = Syntax::PowerShell.assign("A", &all_characters());
        let text = line.strip_prefix("$env:A = '").unwrap().strip_suffix("'\n").unwrap();
        let mut units: Vec<u16> = Vec::new();
        for part in text.split("'+[char]") {
            let (number, part) = part.split_once("+'").unwrap_or(("", part));
            units.extend(number.parse::<u16>());
            assert!(!part.replace("''", "").contains(|c| !matches!(c, ' '..='~') || c == '\''), "{line}");
            units.extend(part.replace("''", "'").encode_utf16());
        }
        assert_eq!(String::from_utf16(&units).unwrap(), all_characters());
    }

    #[test]
    fn powershell_gets_nothing_that_depends_on_the_code_page() {
        let expected = "$env:A = 'J'+[char]246+'rg '+[char]8217+' '+[char]55357+''+[char]56832+''\n";
        assert_eq!(Syntax::PowerShell.assign("A", "Jörg ’ \u{1f600}"), expected);
    }

    #[test]
    fn powershell_has_something_to_evaluate_even_if_nothing_changes() {
        let said = [Syntax::Posix, Syntax::Fish, Syntax::PowerShell].map(|syntax| syntax.commands(&BTreeMap::new()));
        assert_eq!(said, ["", "", "\n"]);
    }

    #[test]
    fn a_name_that_no_shell_knows_is_left_out() {
        let names = ["1A", "BASH_FUNC_a%%", "SERVER.PORT", "_A1"];
        let changes = names.map(|name| (name.to_owned(), Some("x".to_owned()))).into();
        assert_eq!(Syntax::Posix.commands(&changes), "export _A1='x'\n");
    }

    #[test]
    fn unix_path_has_the_directories_of_windows_between_colons() {
        let value = r#"C:\t\shop-1\.venv\Scripts;"D:\My Tools";\\server\tools\bin;bin;"#;
        assert_eq!(unix_path(value), "/c/t/shop-1/.venv/Scripts:/d/My Tools://server/tools/bin:bin");
    }
}
