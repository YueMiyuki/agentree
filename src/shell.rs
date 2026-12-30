//! Runs commands in a checkout, with the variables of its environment.

use crate::path::{file_name, is_remote};
use crate::{fsx, procs};
use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Tells programs in a checkout where the main one is.
pub const MAIN: &str = "AGENTREE_MAIN";

/// Set for programs that we start while we prepare a checkout. If they start agentree again, for example
/// from a git hook, it must not wait for us.
pub const NESTED: &str = "AGENTREE_NESTED";

/// A word as it has to be written in a command that somebody copies into a shell. Whatever is in it, nothing of it is run,
/// because names of branches come from others.
pub fn quoted(word: &str) -> String {
    let is_plain = |c: char| c.is_alphanumeric() || "-_./:+@".contains(c) || cfg!(windows) && c == '\\';
    if !word.is_empty() && word.chars().all(is_plain) {
        word.to_owned()
    } else if cfg!(windows) {
        // All shells of Windows understand double quotes, but within them, some characters mean something to one or the other.
        // With a space instead, the command fails: no branch has one.
        format!("\"{}\"", word.replace(['$', '`', '"', '“', '”', '„'], " "))
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// What stands between two commands if the second needs the first. PowerShell knows `&&` only since version 7, and Windows
/// comes with version 5.
pub const THEN: &str = if cfg!(windows) { "; " } else { " && " };

/// What somebody has to type to run a command in another directory.
pub fn line_in(dir: &Path, command: &str) -> String {
    if dir.as_os_str().is_empty() {
        command.to_owned()
    } else {
        format!("cd {}{THEN}{command}", quoted(&dir.to_string_lossy()))
    }
}

/// The command by which the system runs a line of text.
pub fn command(line: &str) -> Command {
    #[cfg(unix)]
    {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", line]);
        command
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        // The line must reach cmd without the escaping that other programs expect.
        command.args(["/d", "/s", "/c"]).raw_arg(format!("\"{line}\""));
        command
    }
}

/// Runs a command line in `dir`. `adapt` gives it its variables. Its output becomes part of the error if it fails.
pub fn run(line: &str, dir: &Path, adapt: impl FnOnce(&mut Command)) -> Result<()> {
    run_and_record(line, None, dir, adapt)
}

/// The same, but adds a line of text to the file `record` as soon as the command has succeeded. On Unix, that happens even
/// if we are killed before.
pub fn run_and_record(
    line: &str,
    record: Option<(&str, &Path)>,
    dir: &Path,
    adapt: impl FnOnce(&mut Command),
) -> Result<()> {
    let mut command = command(line);
    #[cfg(unix)]
    if let Some((text, file)) = record {
        // The line runs in a shell of its own, because it may end that.
        command = Command::new("/bin/sh");
        command.args(["-c", r#"/bin/sh -c "$1" && printf '%s\n' "$2" >> "$3""#, "sh", line, text]).arg(file);
    }
    adapt(command.current_dir(dir));
    let (is_done, text) = outcome(&mut command).with_context(|| format!("cannot run `{line}`"))?;
    if !is_done {
        bail!("`{line}` failed\n{}", last_lines(&text, 15));
    }
    #[cfg(windows)]
    if let Some((text, file)) = record {
        let open = File::options().create(true).append(true).open(file);
        let written = open.and_then(|mut file| std::io::Write::write_all(&mut file, format!("{text}\n").as_bytes()));
        written.with_context(|| format!("cannot write {}", file.display()))?;
    }
    Ok(())
}

/// Whether `cmd.exe` runs a program on Windows, as it does with all scripts.
fn is_script(program: &OsStr) -> bool {
    let name = file_name(Path::new(program)).to_ascii_lowercase();
    name == "cmd.exe" || [".cmd", ".bat"].iter().any(|ending| name.ends_with(ending))
}

/// Fails for a script in a directory whose path has no drive letter if `cmd.exe` goes to its own directory then.
fn ensure_letter(command: &Command) -> Result<()> {
    let is_script = is_script(command.get_program());
    let Some(dir) = command.get_current_dir().filter(|dir| is_script && is_remote(dir)) else {
        return Ok(());
    };
    // Somebody may have allowed it to stay, with `DisableUNCCheck` in the registry.
    let place = self::command("echo %CD:~0,2%").current_dir(dir).output();
    if place.is_ok_and(|output| output.stdout.starts_with(br"\\")) {
        return Ok(());
    }
    let share: PathBuf = dir.components().take(1).collect();
    bail!(
        "Windows runs no scripts in {}, because the path has no drive letter.\nTo give it one: net use * {}",
        dir.display(),
        quoted(&share.to_string_lossy())
    )
}

/// Runs a program to its end. Returns whether it has succeeded, and the end of what it has printed.
pub fn outcome(command: &mut Command) -> Result<(bool, Vec<u8>)> {
    /// Nobody reads more of it.
    const LIMIT: i64 = 64 << 10;
    ensure_letter(command)?;
    let (log, mut text) = collector()?;
    let status = command.stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log).status()?;
    let mut end = Vec::new();
    if text.seek(SeekFrom::End(-LIMIT)).is_err() {
        text.rewind()?;
    }
    text.take(LIMIT.unsigned_abs()).read_to_end(&mut end)?;
    Ok((status.success(), end))
}

/// Runs a program and collects its output. Ends it if it takes longer than `limit`.
pub fn output_within(command: &mut Command, limit: Duration) -> Result<Output> {
    let ((out, stdout), (err, stderr)) = (collector()?, collector()?);
    let mut child = command.stdin(Stdio::null()).stdout(out).stderr(err).spawn()?;
    let start = Instant::now();
    let mut wait = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > limit {
            // Git leaves the connection to other programs, and takes its locks away if it is asked to end.
            procs::stop(&procs::family(child.id()), Duration::from_secs(3));
            let _ = child.kill();
            let _ = child.wait();
            bail!("no answer after {} seconds", limit.as_secs());
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(20));
    };
    let bytes = |mut file: File| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map(|_| bytes)
    };
    Ok(Output { status, stdout: bytes(stdout)?, stderr: bytes(stderr)? })
}

/// A file for what a program prints, open for writing and for reading. A program that was started in the background
/// would keep a pipe open, and we would wait for it.
fn collector() -> Result<(File, File)> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let mut options = File::options();
    options.append(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let (path, file) = loop {
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("agentree-{}-{number}.log", std::process::id()));
        match options.open(&path) {
            // Left behind by a process of the same number that was interrupted.
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            file => break (path, file),
        }
    };
    let context = || format!("cannot write {}", path.display());
    let both = (file.with_context(context)?, File::open(&path).with_context(context)?);
    // Whoever has it open can go on using it.
    let _ = std::fs::remove_file(&path);
    Ok(both)
}

/// Runs a program to its end, whatever happens to us in the meantime, because there is something to do afterwards. The
/// interrupt key ends only the program, and whoever wants to end us ends the program instead.
pub fn supervise(command: &mut Command) -> Result<ExitStatus> {
    ensure_letter(command)?;
    #[cfg(unix)]
    signals::pass_on();
    #[cfg(windows)]
    {
        unsafe extern "system" fn handled(_event: u32) -> i32 {
            1
        }
        // SAFETY: the handler does nothing, so it may run at any time.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handled), 1) };
    }
    let mut child = command.spawn()?;
    #[cfg(unix)]
    signals::watch(child.id());
    Ok(child.wait()?)
}

#[cfg(unix)]
mod signals {
    use libc::c_int;
    use std::sync::atomic::{AtomicI32, Ordering};

    static CHILD: AtomicI32 = AtomicI32::new(0);
    /// A signal that came before there was a child.
    static EARLY: AtomicI32 = AtomicI32::new(0);

    extern "C" fn nothing(_signal: c_int) {}

    extern "C" fn forward(signal: c_int) {
        match CHILD.load(Ordering::SeqCst) {
            0 => EARLY.store(signal, Ordering::SeqCst),
            // SAFETY: only sends a signal, which is allowed in a handler.
            child => drop(unsafe { libc::kill(child, signal) }),
        }
    }

    /// Unlike ignored signals, handled ones work as usual in programs that we start.
    pub fn pass_on() {
        let (nothing, forward) = (nothing as extern "C" fn(c_int), forward as extern "C" fn(c_int));
        // The terminal sends these to the program as well.
        let quiet = [libc::SIGINT, libc::SIGQUIT].map(|signal| (signal, nothing));
        let forwarded = [libc::SIGTERM, libc::SIGHUP].map(|signal| (signal, forward));
        for (signal, handler) in quiet.into_iter().chain(forwarded) {
            // SAFETY: both handlers use only atomic variables and a call that is allowed there.
            unsafe { libc::signal(signal, handler as libc::sighandler_t) };
        }
    }

    pub fn watch(child: u32) {
        CHILD.store(child.cast_signed(), Ordering::SeqCst);
        let early = EARLY.swap(0, Ordering::SeqCst);
        if early != 0 {
            forward(early);
        }
    }
}

/// The end of a program's output, without empty lines.
pub fn last_lines(output: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(output);
    let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|line| !line.is_empty()).collect();
    lines[lines.len().saturating_sub(limit)..].join("\n")
}

/// Keeps our input and output from programs that are not meant to use them. Windows would pass them on to every program,
/// and whoever reads our output to its end would wait for those that stay in the background.
#[cfg(windows)]
pub fn withhold_streams() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let (input, output, errors) = (std::io::stdin(), std::io::stdout(), std::io::stderr());
    for stream in [input.as_raw_handle(), output.as_raw_handle(), errors.as_raw_handle()] {
        // SAFETY: changes one property of a handle that stays open. Without such a stream it fails, which does no harm.
        unsafe { SetHandleInformation(stream, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Starts this program again in the background. It outlives us and the terminal.
pub fn in_background(args: &[&OsStr]) -> Result<()> {
    let program = std::env::current_exe().context("cannot find the agentree program")?;
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Our working directory may be deleted or moved.
    command.current_dir(home());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        // Without any console, a window would appear for each program that it starts.
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    command.spawn().context("cannot start a background process").map(drop)
}

/// The directory of the user, or one for temporary files if there is none.
pub fn home() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    home.filter(|home| fsx::exists(home)).unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_words_are_not_run() {
        let words = ["a b", "it's", "a$(calc)", "a`calc`", "a&calc|calc", "a\";calc;\"", "a”;calc;“"];
        let expected = if cfg!(windows) {
            [
                r#""a b""#,
                r#""it's""#,
                r#""a (calc)""#,
                r#""a calc ""#,
                r#""a&calc|calc""#,
                r#""a ;calc; ""#,
                r#""a ;calc; ""#,
            ]
        } else {
            ["'a b'", r"'it'\''s'", "'a$(calc)'", "'a`calc`'", "'a&calc|calc'", "'a\";calc;\"'", "'a”;calc;“'"]
        };
        assert_eq!(words.map(quoted), expected);
    }

    #[test]
    fn the_name_of_a_directory_is_not_run() {
        let line = line_in(Path::new("a;calc"), "npm test");
        assert_eq!(line, if cfg!(windows) { "cd \"a;calc\"; npm test" } else { "cd 'a;calc' && npm test" });
    }

    #[test]
    fn run_reports_the_output_of_a_command_that_fails() {
        let error = run("echo broken && exit 3", Path::new("."), |_| ()).unwrap_err();
        assert!(error.to_string().ends_with("failed\nbroken"), "{error}");
    }

    #[test]
    fn only_a_command_that_has_succeeded_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("it's done");
        for line in ["exit 1", "exit 0"] {
            assert_eq!(run_and_record(line, Some((line, &file)), Path::new("."), |_| ()).is_ok(), line == "exit 0");
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), "exit 0\n");
    }

    #[cfg(windows)]
    #[test]
    fn a_script_is_not_run_where_windows_would_go_to_another_directory() {
        let refusal = |dir| format!("{:#}", run("echo x", Path::new(dir), |_| ()).unwrap_err());
        assert!(refusal(r"\\localhost\share\shop-1").ends_with(r"net use * \\localhost\share"));
        // This one exists, and administrators can open it.
        assert!(refusal(r"\\localhost\C$\Windows").contains("Windows runs no scripts in"));
    }

    #[test]
    fn a_program_is_a_script_only_by_its_whole_name_or_its_ending() {
        let scripts = ["cmd.exe", "CMD.EXE", "npm.cmd", "gradlew.BAT"].map(|name| is_script(OsStr::new(name)));
        let others = ["sqlcmd.exe", "TOTALCMD.EXE", "node.exe"].map(|name| is_script(OsStr::new(name)));
        assert_eq!((scripts, others), ([true; 4], [false; 3]));
    }

    #[test]
    fn outcome_passes_over_files_of_an_interrupted_process() {
        let place = |number| std::env::temp_dir().join(format!("agentree-{}-{number}.log", std::process::id()));
        let left: Vec<PathBuf> = (0..100).map(place).filter(|path| File::create_new(path).is_ok()).collect();
        let done = outcome(&mut command("echo done"));
        left.iter().for_each(|path| std::fs::remove_file(path).unwrap());
        assert!(done.unwrap().1.starts_with(b"done"));
    }

    #[test]
    fn output_within_returns_large_outputs() {
        let line =
            if cfg!(windows) { "for /l %i in (1,1,30000) do @echo 123456789" } else { "yes 123456789 | head -30000" };
        let output = output_within(&mut command(line), Duration::from_secs(20)).unwrap();
        assert_eq!(output.stdout.split(|b| *b == b'\n').count(), 30_001);
    }

    #[cfg(unix)]
    #[test]
    fn output_within_does_not_wait_for_programs_in_the_background() {
        let start = Instant::now();
        let output = output_within(&mut command("sleep 20 & echo $!"), Duration::from_secs(10)).unwrap();
        let sleeper = String::from_utf8(output.stdout).unwrap().trim_end().parse().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        procs::stop(&[procs::find(sleeper).unwrap()], Duration::from_secs(3));
    }

    #[test]
    fn output_within_ends_a_program_that_takes_too_long() {
        // Windows has no program that only waits and works without a terminal.
        let line = if cfg!(windows) { "for /l %i in (1,0,2) do @rem" } else { "exec sleep 30" };
        let error = output_within(&mut command(line), Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().starts_with("no answer"), "{error}");
    }

    /// The key ends all programs of a group.
    #[cfg(unix)]
    #[test]
    fn output_within_gives_no_program_a_group_of_its_own() {
        let line = "kill -s 0 -- $$ && ! kill -s 0 -- -$$";
        let output = output_within(&mut command(line), Duration::from_secs(20)).unwrap();
        assert!(output.status.success(), "the interrupt key does not reach it");
    }

    #[cfg(unix)]
    #[test]
    fn output_within_ends_what_the_program_has_started() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("number");
        let line = format!("sleep 30 & echo $! > {}; wait", quoted(&file.to_string_lossy()));
        output_within(&mut command(&line), Duration::from_secs(1)).unwrap_err();
        let number = std::fs::read_to_string(&file).unwrap().trim().parse().unwrap();
        let start = Instant::now();
        while crate::procs::find(number).is_some() {
            assert!(start.elapsed() < Duration::from_secs(5), "sleep is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(windows)]
    #[test]
    fn output_within_ends_what_cmd_has_started() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = command("ping -n 30 127.0.0.1");
        output_within(command.current_dir(dir.path()), Duration::from_secs(1)).unwrap_err();
        let top = crate::path::canonical(dir.path()).unwrap();
        let start = Instant::now();
        while !crate::procs::working_in(&top).is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5), "ping is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn last_lines_leaves_out_empty_lines() {
        assert_eq!(last_lines(b"a\n\nb\nc\n\n", 2), "b\nc");
    }
}
