//! Preparations that are interrupted, fail in part, or are repeated.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, read, rename, write};
use std::path::{Path, PathBuf};

/// Settings of a project with two servers.
const SETTINGS: &str = "PORT=3000\nAPI_PORT=3001\nAPI_URL=http://localhost:3001/v1\n";

/// A project with commands of its own. The files `*.log` tell which of them have run.
fn shop(setup: &[&str]) -> Lab {
    let lab = Lab::new(&[(".gitignore", ".env\n*.log\n"), ("agentree.toml", &setup_of(setup)), ("a.txt", "one\n")]);
    write(&lab.main, &[(".env", SETTINGS)]);
    lab
}

fn setup_of(commands: &[&str]) -> String {
    let commands: Vec<String> = commands.iter().map(|command| format!("{command:?}")).collect();
    format!("setup = [{}]\n", commands.join(", "))
}

/// A command that writes a line to `name.log`. Works in every shell.
fn note(name: &str) -> String {
    format!("git config --file {name}.log --add run.of {name}")
}

/// A command that fails as long as there is no branch `ready`.
const NEEDS_BRANCH: &str = "git rev-parse --quiet --verify refs/heads/ready";

/// How often the command that `note` has made was run.
fn runs(top: &Path, name: &str) -> usize {
    std::fs::read_to_string(top.join(format!("{name}.log"))).unwrap_or_default().matches("of =").count()
}

fn new(lab: &Lab, branch: &str) -> (PathBuf, Said) {
    let said = lab.agentree_in(&lab.main, &["new", branch]);
    (PathBuf::from(said.out.trim_end()), said)
}

#[test]
fn a_repeated_preparation_goes_on_with_the_command_that_failed() {
    let lab = shop(&[&note("first"), NEEDS_BRANCH, &note("last")]);
    let (top, said) = new(&lab, "a");
    assert_eq!((said.code, runs(&top, "first"), runs(&top, "last")), (3, 1, 0), "{}", said.err);
    lab.git(&["branch", "ready"]);
    let (again, said) = new(&lab, "a");
    assert_eq!((said.code, runs(&top, "first"), runs(&top, "last")), (0, 1, 1), "{}", said.err);
    assert_eq!(again, top);
    lab.checkout("a");
    assert_eq!(runs(&top, "last"), 1);
}

#[test]
fn a_checkout_that_exists_gets_changed_settings() {
    let lab = shop(&[&note("first")]);
    let top = lab.checkout("a");
    let setup = setup_of(&[&note("first"), &note("last")]);
    write(&lab.main, &[("agentree.toml", &format!("{setup}[ports]\nweb = 5173\n"))]);
    lab.checkout("a");
    assert_eq!((runs(&top, "first"), runs(&top, "last")), (1, 1));
    assert!(lab.list()[0]["variables"]["AGENTREE_PORT_WEB"].is_string());
}

/// It may be one that fills a database, in which somebody has worked since.
#[test]
fn a_command_that_has_run_does_not_run_again_when_others_are_added_before_it() {
    let lab = shop(&[&note("first")]);
    let top = lab.checkout("a");
    write(&lab.main, &[("agentree.toml", &setup_of(&[&note("new"), &note("first")]))]);
    lab.checkout("a");
    assert_eq!((runs(&top, "new"), runs(&top, "first")), (1, 1));
    // Whoever lists a command twice wants it to run twice.
    write(&lab.main, &[("agentree.toml", &setup_of(&[&note("first"), &note("new"), &note("first")]))]);
    lab.checkout("a");
    lab.checkout("a");
    assert_eq!((runs(&top, "new"), runs(&top, "first")), (1, 2));
}

#[test]
fn an_error_does_not_delete_a_checkout_that_has_its_files() {
    for is_used in [false, true] {
        let lab = shop(&[]);
        if is_used {
            lab.checkout("a");
            lab.agentree(&["rm", "a"]);
            lab.settle();
        }
        // Somebody may work there while this runs. After it, git cannot say which commit is checked out.
        let setup = [&*note("first"), "git symbolic-ref HEAD refs/heads/none"];
        write(&lab.main, &[("agentree.toml", &setup_of(&setup))]);
        let (top, said) = new(&lab, "b");
        assert_eq!((said.code, runs(&top, "first")), (3, 1), "used: {is_used}: {}", said.err);
        assert!(said.err.contains("has no commits yet"), "{}", said.err);
    }
}

/// Such as without a connection to the server that has the large files of a project.
#[test]
fn nothing_is_left_of_a_checkout_in_which_git_has_failed() {
    for is_used in [false, true] {
        let lab = shop(&[]);
        lab.git(&["switch", "-q", "-c", "a"]);
        // Git converts the first file and stops at the second one.
        let attributes = "*.txt filter=small\n*.bin filter=large\n";
        write(&lab.main, &[(".gitattributes", attributes), ("a.txt", "two\n"), ("b.bin", "")]);
        lab.commit("a large file");
        lab.git(&["switch", "-q", "main"]);
        lab.git(&["config", "filter.small.smudge", "read line; echo \"the $line\""]);
        lab.git(&["config", "filter.small.clean", "read the line; echo \"$line\""]);
        lab.git(&["config", "filter.large.smudge", "exit 1"]);
        lab.git(&["config", "filter.large.required", "true"]);
        for args in [&["new", "a"][..], &["new", "b", "--from", "a"]] {
            if is_used {
                lab.checkout("c");
                lab.agentree(&["rm", "c"]);
                lab.settle();
            }
            let said = lab.agentree_in(&lab.main, args);
            assert_eq!(said.code, 1, "{}", said.err);
            lab.settle();
            let left = (lab.slots(), lab.git(&["branch", "--list", "b"]));
            assert_eq!(left, (vec![], String::new()), "{args:?}, used: {is_used}");
        }
    }
}

/// Every git that writes to the settings of the repository locks them for a moment.
#[test]
fn a_branch_follows_that_of_the_remote_even_if_the_settings_were_locked_at_first() {
    let origin = shop(&[]);
    origin.git(&["branch", "a"]);
    let lab = Lab::clone_of(&origin.main);
    let lock = lab.main.join(".git/config.lock");
    write(&lab.main, &[(".git/config.lock", "")]);
    assert_eq!(new(&lab, "a").1.code, 1);
    std::fs::remove_file(lock).unwrap();
    let top = lab.checkout("a");
    assert_eq!(lab.git_in(&top, &["rev-parse", "--abbrev-ref", "a@{upstream}"]), "origin/a");
}

#[test]
fn the_next_branch_runs_all_commands_again() {
    let lab = shop(&[&note("first")]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    assert_eq!(runs(&lab.checkout("b"), "first"), 1);
}

#[test]
fn settings_stay_as_they_are_when_a_preparation_is_repeated() {
    let lab = shop(&[NEEDS_BRANCH]);
    let (top, _) = new(&lab, "a");
    let settings = read(top.join(".env")) + "FEATURE=1\n";
    write(&top, &[(".env", &settings)]);
    let before = lab.slots().remove(0);
    let (_, said) = new(&lab, "a");
    let after = lab.slots().remove(0);
    assert_eq!(read(top.join(".env")), settings, "{}", said.err);
    for name in ["ports", "changes", "start", "variables", "notes", "problems"] {
        assert_eq!(after[name], before[name], "{name}");
    }
}

/// They are copies, and so is what protects them.
#[cfg(unix)]
#[test]
fn protected_settings_are_changed_when_a_preparation_is_repeated() {
    use std::os::unix::fs::PermissionsExt;
    let lab = shop(&[NEEDS_BRANCH]);
    write(&lab.main, &[("api/.env", SETTINGS)]);
    let (top, _) = new(&lab, "a");
    // This is what it leaves if it is interrupted before it changes them.
    write(&top, &[("api/.env", SETTINGS)]);
    let set = |mode| std::fs::set_permissions(top.join("api"), std::fs::Permissions::from_mode(mode)).unwrap();
    set(0o555);
    let (_, said) = new(&lab, "a");
    set(0o755);
    assert!(!read(top.join("api/.env")).contains("3000"), "{}", said.err);
}

#[test]
fn a_hook_of_the_project_that_has_failed_runs_again() {
    let lab = shop(&[]);
    let hook =
        "#!/bin/sh\ngit config --file hook.log --add run.of hook\ngit rev-parse --quiet --verify refs/heads/ready\n";
    common::write_program(&lab.main.join(".git/hooks"), "post-checkout", "", "");
    std::fs::write(lab.main.join(".git/hooks/post-checkout"), hook).unwrap();
    let (top, said) = new(&lab, "a");
    assert_eq!((said.code, runs(&top, "hook")), (3, 1), "{}", said.err);
    lab.git(&["branch", "ready"]);
    let (_, said) = new(&lab, "a");
    assert_eq!((said.code, runs(&top, "hook")), (0, 2), "{}", said.err);
    lab.checkout("a");
    assert_eq!(runs(&top, "hook"), 2);
}

#[test]
fn adopting_a_worktree_twice_changes_nothing() {
    let lab = shop(&[&note("first")]);
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
    assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
    let settings = read(top.join(".env")).replace("API_PORT", "# mine\nAPI_PORT");
    write(&top, &[(".env", &settings)]);
    let said = lab.agentree_in(&top, &["adopt"]);
    assert_eq!((said.code, runs(&top, "first")), (0, 1), "{}", said.err);
    assert_eq!(read(top.join(".env")), settings);
}

#[test]
fn adopting_a_worktree_hides_what_only_the_main_checkout_ignores() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
    write(&lab.main, &[(".gitignore", ".env\nsecret.key\n"), (".env", "PORT=3000\n"), ("secret.key", "")]);
    write(&top, &[("idea.txt", "")]);
    assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? idea.txt");
    assert!(top.join(".env").exists() && !top.join("secret.key").exists());
}

#[test]
fn a_worktree_that_was_made_again_under_the_same_name_is_prepared_again() {
    let lab = shop(&[&note("first")]);
    let top = lab.root().join("mine");
    let add = |branch| lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", branch]);
    add("a");
    lab.agentree_in(&top, &["adopt"]);
    let settings = read(top.join(".env"));
    lab.git(&["worktree", "remove", "--force", top.to_str().unwrap()]);
    add("b");
    let said = lab.agentree_in(&top, &["adopt"]);
    assert_eq!((said.code, runs(&top, "first")), (0, 1), "{}", said.err);
    assert_eq!(read(top.join(".env")), settings, "it keeps the ports");
    assert_eq!(lab.slots()[0]["lease"]["name"], "b");
}

#[test]
fn a_checkout_that_somebody_has_moved_can_be_adopted() {
    let lab = shop(&[]);
    let (top, moved) = (lab.checkout("a"), lab.root().join("elsewhere"));
    write(&top, &[("idea.txt", "one\n")]);
    rename(&top, &moved);
    // This is when agentree notices.
    lab.checkout("b");
    lab.settle();
    let said = lab.agentree_in(&moved, &["adopt"]);
    assert_eq!(said.code, 0, "{}", said.err);
    assert_eq!(lab.git_in(&moved, &["status", "--porcelain", "--branch"]), "## a\n?? idea.txt");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    assert_eq!(read(moved.join("idea.txt")), "one\n", "whoever has moved it decides what happens to it");
}

#[test]
fn work_in_a_kept_checkout_survives_an_adoption_that_fails() {
    let lab = shop(&[]);
    let top = lab.checkout("a");
    write(&top, &[("idea.txt", "")]);
    lab.agentree(&["rm", "a"]);
    let index = lab.main.join(".git/index");
    let whole = std::fs::read(&index).unwrap();
    std::fs::write(&index, "damaged").unwrap();
    let said = lab.agentree_in(&top, &["adopt"]);
    assert_eq!(said.code, 1, "{}", said.err);
    std::fs::write(&index, whole).unwrap();
    lab.checkout("b");
    lab.settle();
    assert!(top.join("idea.txt").exists());
}

#[test]
fn a_command_that_leaves_a_server_running_does_not_keep_us_waiting() {
    let server = if cfg!(windows) { "start /b ping -n 20 127.0.0.1" } else { "sleep 20 &" };
    let lab = shop(&[server]);
    let start = std::time::Instant::now();
    lab.checkout("a");
    assert!(start.elapsed().as_secs() < 15, "{:?}", start.elapsed());
}

/// After a power failure, a file can be there without its contents.
#[test]
fn whoever_looks_for_work_hears_that_the_description_of_its_checkout_is_damaged() {
    let lab = shop(&[]);
    let top = lab.checkout("a");
    write(&top, &[("idea.txt", "mine")]);
    lab.agentree(&["rm", "a"]);
    lab.settle();
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", "")]);
    let advice = format!("to go on with it: agentree adopt {}", top.display());
    let listed = lab.agentree(&["ls"]).out;
    assert!(listed.contains("shop-1.json is damaged") && listed.contains(&advice), "{listed}");
    let (next, said) = new(&lab, "b");
    assert!(next != top && said.err.contains(&advice), "{}", said.err);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    let listed = lab.agentree(&["ls"]).out;
    assert!(listed.contains("1 uncommitted file") && !listed.contains("damaged"), "{listed}");
    assert_eq!((lab.checkout("shop-1"), read(top.join("idea.txt"))), (top, "mine".into()));
}

#[test]
fn what_an_interrupted_cleaning_has_left_goes_with_any_command() {
    let lab = shop(&[]);
    lab.checkout("a");
    lab.settle();
    for command in [&["new", "a"][..], &["run", "a", "--", "git", "status"], &["rm", "a"]] {
        write(&lab.main, &[(".git/agentree/trash/shop-1.old/a.txt", "")]);
        lab.agentree(command);
        lab.settle();
    }
}

#[test]
fn whoever_reads_our_output_does_not_wait_for_the_background_process() {
    let drop = if cfg!(windows) { "ping -n 20 127.0.0.1" } else { "sleep 20" };
    let database = format!("[[database]]\nname = 'x'\ncreate = 'exit 0'\ndrop = '{drop}'\n");
    let lab = Lab::new(&[("agentree.toml", &database)]);
    lab.checkout("a");
    let start = std::time::Instant::now();
    lab.agentree(&["rm", "a"]);
    assert!(start.elapsed().as_secs() < 15, "{:?}", start.elapsed());
}

#[cfg(unix)]
mod interrupted {
    use super::*;
    use common::{path_with, say, write_program};
    use serde_json::Value;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Starts to prepare a checkout. Returns in the middle of the project's own command, or of a program in `bin` that
    /// takes the place of another one.
    fn begin(lab: &Lab, args: &[&str], dir: &Path, top: &Path) -> Child {
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), dir);
        start(command.args(args).env("PATH", path_with(&lab.root().join("bin"))), top)
    }

    /// Starts a command. Returns as soon as something that it has started says that it has begun.
    fn start(command: &mut Command, top: &Path) -> Child {
        let child = command.process_group(0).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let start = Instant::now();
        while !top.join("began.log").exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "{:?}", common::names_in(top));
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    }

    /// Ends the preparation together with everything that it has started. That is what happens when somebody presses
    /// Ctrl-C, or when an agent has waited too long.
    fn interrupt(lab: &Lab, args: &[&str], dir: &Path, top: &Path) {
        let mut child = begin(lab, args, dir, top);
        let group = format!("-{}", child.id());
        let kill = || say(Command::new("kill").args(["-KILL", "--", &group])).code == 0;
        assert!(kill());
        child.wait().unwrap();
        let slots = lab.main.join(".git/agentree/slots");
        for name in common::names_in(&slots).iter().filter(|name| name.ends_with(".lock")) {
            let lock = std::fs::File::open(slots.join(name)).unwrap();
            // A program that was just being started can escape, and all of them take a moment to end.
            while lock.try_lock().is_err() {
                kill();
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = lock.unlock();
        }
        // From now on, nothing takes long.
        write(&lab.main, &[("agentree.toml", &setup_of(&[&note("first")]))]);
    }

    /// Lets every git run `first` before it does its work, in commands that are to be interrupted.
    fn delay_git(lab: &Lab, first: &str) {
        let program = format!("{first}\nPATH=${{PATH#*:}}\nexec git \"$@\"");
        write_program(&lab.root().join("bin"), "git", &program, "");
    }

    /// A project whose preparation takes long.
    fn slow_shop() -> Lab {
        shop(&["touch began.log && sleep 60"])
    }

    #[test]
    fn work_in_a_checkout_that_was_not_completed_is_not_deleted() {
        let lab = slow_shop();
        let top = lab.root().join("shop-1");
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        write(&top, &[("a.txt", "two\n"), ("idea.txt", "")]);
        lab.checkout("b");
        lab.settle();
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M a.txt\n?? idea.txt");
    }

    #[test]
    fn asking_again_completes_the_same_checkout() {
        let lab = slow_shop();
        let top = lab.root().join("shop-1");
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        assert_eq!(lab.list()[0]["problems"][0], "the preparation has not come to its end");
        write(&top, &[("idea.txt", "")]);
        assert_eq!(lab.checkout("a"), top);
        assert_eq!((lab.list()[0]["problems"].as_array().unwrap().len(), runs(&top, "first")), (0, 1));
        assert!(top.join("idea.txt").exists() && read(top.join(".env")).contains("API_PORT=20"));
    }

    #[test]
    fn the_list_tells_whether_a_preparation_goes_on() {
        let lab = shop(&["touch began.log && sleep 2"]);
        let top = lab.root().join("shop-1");
        let state = || lab.list()[0]["state"].as_str().unwrap().to_owned();
        let mut child = begin(&lab, &["new", "a"], &lab.main, &top);
        let during = state();
        child.wait().unwrap();
        assert_eq!((during.as_str(), state().as_str()), ("changing", "ready"));
        std::fs::remove_file(top.join("began.log")).unwrap();
        interrupt(&lab, &["new", "b"], &lab.main, &lab.root().join("shop-2"));
        let states: Vec<_> = lab.list().iter().map(|slot| slot["state"].as_str().unwrap().to_owned()).collect();
        assert!(states.contains(&"interrupted".to_owned()), "{states:?}");
    }

    #[test]
    fn a_server_that_an_interrupted_preparation_has_left_running_is_named() {
        let lab = shop(&["echo $$ > server.log; touch began.log; exec sleep 60"]);
        let top = lab.root().join("shop-1");
        let mut child = begin(&lab, &["new", "a"], &lab.main, &top);
        child.kill().unwrap();
        child.wait().unwrap();
        let state = lab.list()[0]["state"].clone();
        let (_, said) = new(&lab, "a");
        let advice = said.err.lines().last().unwrap_or_default().split(": ").last().unwrap();
        assert_eq!(advice, format!("kill {}", read(top.join("server.log")).trim()), "{}", said.err);
        assert_eq!(say(Command::new("sh").args(["-c", advice])).code, 0);
        assert_eq!((state, said.code), ("interrupted".into(), 1));
        write(&lab.main, &[("agentree.toml", "")]);
        assert_eq!(lab.checkout("a"), top);
    }

    #[test]
    fn a_preparation_that_goes_on_is_not_taken_for_an_interrupted_one_if_the_program_has_another_name() {
        let lab = shop(&["touch began.log; until [ -e go.log ]; do sleep 0.02; done"]);
        let (program, top) = (lab.root().join("at"), lab.root().join("shop-1"));
        common::copy_program(Path::new(env!("CARGO_BIN_EXE_agentree")), &program);
        let request = || {
            let mut command = lab.command(&program, &lab.main);
            command.args(["new", "a"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap()
        };
        let mut first = request();
        while !top.join("began.log").exists() {
            assert!(first.try_wait().unwrap().is_none(), "it has failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut second = request();
        let mut line = String::new();
        BufReader::new(second.stderr.as_mut().unwrap()).read_line(&mut line).unwrap();
        write(&top, &[("go.log", "")]);
        assert_eq!([first, second].map(|mut child| child.wait().unwrap().code()), [Some(0); 2]);
        assert_eq!(line, "waiting until another agentree is done with the checkout of a\n");
    }

    #[test]
    fn whoever_waits_for_a_checkout_learns_that_it_starts_somewhere_else() {
        let lab = slow_branch();
        let wait = "touch began.log; until [ -e ../go.log ]; do sleep 0.02; done; cat";
        lab.git(&["config", "filter.slow.smudge", wait]);
        let mut first = begin(&lab, &["new", "b", "--from", "a"], &lab.main, &lab.root().join("shop-1"));
        let others = ["a", "main"].map(|from| {
            let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
            command.args(["new", "b", "--from", from]).stdout(Stdio::null()).stderr(Stdio::piped());
            let mut child = command.spawn().unwrap();
            let mut said = BufReader::new(child.stderr.take().unwrap());
            // This is where it says that it waits.
            said.read_line(&mut String::new()).unwrap();
            (child, said)
        });
        write(lab.root(), &[("go.log", "")]);
        first.wait().unwrap();
        let has_note = others.map(|(mut child, said)| {
            let lines: Vec<String> = said.lines().map(Result::unwrap).collect();
            assert_eq!(child.wait().unwrap().code(), Some(0), "{lines:?}");
            lines.iter().any(|line| line.contains("b exists already, so it does not start from main"))
        });
        assert_eq!(has_note, [false, true]);
    }

    #[test]
    fn a_checkout_that_was_not_completed_can_be_given_back() {
        let lab = slow_shop();
        interrupt(&lab, &["new", "a"], &lab.main, &lab.root().join("shop-1"));
        lab.agentree(&["rm", "a"]);
        let next = lab.checkout("b");
        assert_eq!((lab.slots().len(), runs(&next, "first")), (1, 1));
        assert_eq!(read(next.join(".env")).lines().count(), SETTINGS.lines().count());
    }

    /// A project with a branch `a` that takes long to check out after its first file.
    fn slow_branch() -> Lab {
        let lab = shop(&[]);
        lab.git(&["switch", "-q", "-c", "a"]);
        write(&lab.main, &[(".gitattributes", "*.txt filter=slow\n"), ("a.txt", "two\n"), ("b.txt", "two\n")]);
        lab.commit("slow to check out");
        lab.git(&["switch", "-q", "main"]);
        lab.git(&["config", "filter.slow.smudge", "if mkdir ../first; then cat; else touch began.log; sleep 60; fi"]);
        lab
    }

    #[test]
    fn a_checkout_in_which_files_are_missing_is_neither_given_back_nor_adopted() {
        let lab = slow_branch();
        let (top, moved) = (lab.root().join("shop-1"), lab.root().join("moved"));
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        let mut said = vec![lab.agentree_in(&lab.main, &["rm", "a"]), lab.agentree_in(&top, &["adopt"])];
        rename(&top, &moved);
        said.push(lab.agentree_in(&moved, &["adopt"]));
        rename(&moved, &top);
        let advice = "To delete it with everything that somebody may have put into";
        let refusal =
            format!("the preparation of a was interrupted\n{advice} {}: agentree rm --purge a", top.display());
        for said in said {
            assert_eq!(said.err, format!("agentree: {refusal}\n"));
        }
        lab.agentree(&["rm", "--purge", "a"]);
        lab.settle();
        assert_eq!(lab.slots().len(), 0);
    }

    #[test]
    fn a_branch_starts_anew_if_its_first_checkout_was_not_completed() {
        let lab = slow_branch();
        let first = lab.root().join("shop-1");
        interrupt(&lab, &["new", "b", "--from", "a"], &lab.main, &first);
        lab.git(&["config", "--unset", "filter.slow.smudge"]);
        // The next one ends just before it deletes the branch.
        std::fs::remove_file(first.join("began.log")).unwrap();
        delay_git(
            &lab,
            "case $* in *'update-ref -d'*) mkdir ../shop-1 && touch ../shop-1/began.log && sleep 60;; esac",
        );
        interrupt(&lab, &["new", "b"], &lab.main, &first);
        let top = lab.checkout("b");
        assert_eq!(lab.git_in(&top, &["rev-parse", "HEAD"]), lab.git(&["rev-parse", "main"]));
    }

    #[test]
    fn a_worktree_for_an_agent_starts_where_the_one_did_that_was_not_completed() {
        let lab = slow_branch();
        // As if this had been fetched. What the main checkout has was not pushed yet.
        lab.git(&["update-ref", "refs/remotes/origin/main", "a"]);
        lab.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
        interrupt(&lab, &["new", "b", "--from", "origin/main"], &lab.main, &lab.root().join("shop-1"));
        lab.git(&["config", "--unset", "filter.slow.smudge"]);
        let top = lab.hook("WorktreeCreate", &lab.main, &[("name", "b")]);
        assert_eq!(lab.git_in(Path::new(top.trim_end()), &["rev-parse", "HEAD"]), lab.git(&["rev-parse", "a"]));
    }

    #[test]
    fn a_checkout_that_was_not_completed_stays_if_somebody_asks_for_its_branch_there() {
        let lab = slow_branch();
        let top = lab.root().join("shop-1");
        interrupt(&lab, &["new", "b", "--from", "a"], &lab.main, &top);
        lab.git(&["config", "--unset", "filter.slow.smudge"]);
        let said = lab.agentree_in(&top, &["new", "b"]);
        assert_eq!(said.code, 0, "{}", said.err);
        assert!(top.exists() && read(Path::new(said.out.trim_end()).join("b.txt")) == "two\n", "{}", said.err);
    }

    /// Interrupts a command that checks out the files of the [branch](slow_branch) while some of them are missing. The
    /// checkout was made for that, or another branch has used it before.
    fn leave_incomplete(lab: &Lab, args: &[&str], is_used: bool) -> PathBuf {
        if is_used {
            lab.checkout("b");
            lab.agentree(&["rm", "b"]);
            lab.settle();
        }
        let top = lab.root().join(if is_used { "shop-2" } else { "shop-1" });
        interrupt(lab, args, &lab.main, &top);
        std::fs::remove_file(top.join("began.log")).unwrap();
        lab.git(&["config", "--unset", "filter.slow.smudge"]);
        top
    }

    /// A checkout of the branch `a` in which files are missing.
    fn incomplete(is_used: bool) -> (Lab, PathBuf) {
        let lab = slow_branch();
        let top = leave_incomplete(&lab, &["new", "a"], is_used);
        (lab, top)
    }

    #[test]
    fn what_an_interruption_has_left_is_deleted_if_nobody_has_worked_there() {
        let (new, detached) = (&["new", "a"][..], &["new", "x", "--detach", "--from", "a"][..]);
        // Git for Windows converts the ends of lines.
        for (args, is_used, crlf) in [(new, false, "false"), (new, true, "true"), (detached, false, "false")] {
            let lab = slow_branch();
            lab.git(&["config", "core.autocrlf", crlf]);
            let top = leave_incomplete(&lab, args, is_used);
            // Git may have made the next file already, but writes to it later.
            write(&top, &[("b.txt", "")]);
            // This name means the tag to git, unless it is told that it is a branch.
            lab.git(&["tag", "a", "main"]);
            lab.checkout("c");
            lab.settle();
            assert!(!top.exists() && lab.slots().len() == 1, "{args:?}, used: {is_used}: {:?}", lab.list());
        }
    }

    #[test]
    fn whoever_waits_until_another_command_has_looked_at_what_was_left_gets_a_checkout_as_well() {
        let (lab, top) = incomplete(false);
        write(&top, &[("idea.txt", "")]);
        let wait = "touch ../shop-1/began.log; until [ -e ../shop-1/go.log ]; do sleep 0.02; done";
        delay_git(&lab, &format!("case $* in *status*) {wait};; esac"));
        let mut first = begin(&lab, &["new", "b"], &lab.main, &top);
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
        let mut second = command.args(["new", "a"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
        let mut said = BufReader::new(second.stderr.take().unwrap()).lines().map(Result::unwrap);
        assert_eq!(said.next().unwrap(), "waiting until another agentree is done with the checkout of a");
        write(&top, &[("go.log", "")]);
        let said = said.collect::<Vec<_>>().join("\n");
        assert_eq!([first.wait(), second.wait()].map(|end| end.unwrap().code()), [Some(0); 2], "{said}");
        assert!(top.join("idea.txt").exists() && lab.checkout("a") != top);
    }

    /// Changes what is written down about the lease of the only checkout.
    fn change_lease(lab: &Lab, change: impl FnOnce(&mut Value)) -> Value {
        let mut slot = lab.slots().remove(0);
        change(&mut slot["lease"]);
        write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
        slot
    }

    fn move_to_another_system(lease: &mut Value) {
        lease["places"] = serde_json::json!([{ "machine": "4d1c0a7e", "boot": "1", "space": "" }]);
    }

    /// Nobody can see from here whether somebody has a lock there.
    #[test]
    fn a_checkout_that_may_be_in_preparation_on_another_system_stays_as_it_is() {
        let (lab, top) = incomplete(false);
        let slot = change_lease(&lab, move_to_another_system);
        let (_, said) = new(&lab, "a");
        assert_eq!((said.code, lab.slots()), (1, vec![slot]), "{}", said.err);
        assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "a");
        let state = "goes on in another container or on another machine, unless it was interrupted there";
        let advice = "To delete it with everything that somebody may have put into";
        let place = top.display();
        assert_eq!(
            said.err,
            format!("agentree: the preparation of a {state}\n{advice} {place}: agentree rm --purge --force a\n")
        );
        lab.agentree(&["rm", "--purge", "--force", "a"]);
        lab.checkout("a");
    }

    /// A free checkout that a program on another system has picked for the branch `a`.
    fn picked_elsewhere() -> (Lab, PathBuf) {
        let lab = shop(&[]);
        lab.checkout("a");
        let mut lease = lab.slots().remove(0)["lease"].take();
        lab.agentree(&["rm", "a"]);
        lab.settle();
        let mut slot = lab.slots().remove(0);
        move_to_another_system(&mut lease);
        (slot["phase"], slot["lease"]) = ("chosen".into(), lease);
        write(&lab.main, &[(".git/agentree/slots/shop-2.json", &slot.to_string())]);
        let top = lab.root().join("shop-2");
        (lab, top)
    }

    #[test]
    fn a_checkout_that_somebody_on_another_system_may_be_about_to_get_stays_as_it_is() {
        let (lab, _) = picked_elsewhere();
        let before = lab.slots();
        let (_, said) = new(&lab, "a");
        assert_eq!((said.code, lab.slots()), (1, before), "{}", said.err);
    }

    #[test]
    fn work_in_a_checkout_that_somebody_on_another_system_was_about_to_get_is_not_deleted() {
        let (lab, top) = picked_elsewhere();
        write(&top, &[("idea.txt", "")]);
        let listed = lab.agentree(&["ls"]).out;
        assert!(listed.contains("being prepared") && lab.list()[0]["state"] == "changing", "{listed}");
        let said = lab.agentree(&["rm", "--purge", "--force", "a"]).err;
        assert_ne!(lab.checkout("a"), top);
        lab.settle();
        assert!(top.join("idea.txt").exists(), "{said}");
    }

    #[test]
    fn what_an_interruption_on_another_system_has_left_is_deleted_a_day_later() {
        let (lab, top) = incomplete(false);
        change_lease(&lab, |lease| {
            move_to_another_system(lease);
            lease["since"] = (lease["since"].as_u64().unwrap() - 86_400).into();
        });
        // Whoever only wants to delete it hears how.
        let said = lab.agentree_in(&lab.main, &["rm", "a"]);
        assert!(said.err.ends_with(": agentree rm --purge --force a\n"), "{}", said.err);
        lab.checkout("a");
        lab.settle();
        assert!(!top.exists() && lab.slots().len() == 1, "{:?}", lab.list());
    }

    /// The kernel gives the number of a space for processes again as soon as it is free, so the next container often has
    /// the same one.
    #[cfg(target_os = "linux")]
    #[test]
    fn whoever_was_interrupted_in_a_container_on_this_machine_can_go_on_in_another_one() {
        let (lab, top) = incomplete(false);
        change_lease(&lab, |lease| lease["places"][0]["machine"] = "4d1c0a7e".into());
        lab.checkout("a");
        lab.settle();
        assert!(!top.exists() && lab.slots().len() == 1, "{:?}", lab.list());
    }

    #[test]
    fn copies_of_what_the_main_checkout_has_not_committed_are_no_work() {
        // Git may have been told not to look at the edited file.
        for mark in ["--no-assume-unchanged", "--assume-unchanged", "--skip-worktree"] {
            let lab = shop(&[]);
            lab.git(&["update-index", mark, "a.txt"]);
            lab.git(&["clone", "-q", ".", "tool"]);
            write(&lab.main, &[("a.txt", "mine"), ("notes/idea.txt", "")]);
            // We ask for new files while everything is copied.
            delay_git(&lab, "case $* in *--others*) touch ../shop-1/began.log && sleep 60;; esac");
            let top = lab.root().join("shop-1");
            interrupt(&lab, &["new", "a"], &lab.main, &top);
            std::fs::remove_file(top.join("began.log")).unwrap();
            lab.checkout("b");
            lab.settle();
            assert!(!top.exists() && lab.slots().len() == 1, "{mark}: {:?}", lab.list());
        }
    }

    /// A filter for the files of a submodule. It keeps git waiting when it writes the second one.
    const SLOW: &str =
        "if mkdir ../../first || ! mkdir ../../second; then cat; else touch ../began.log; sleep 60; fi 2>/dev/null";

    /// A checkout of the branch `a`, which wants another commit of the submodule `lib`. Its preparation was interrupted when
    /// the first of the files of that was there.
    fn incomplete_submodule(is_used: bool) -> ([Lab; 2], PathBuf) {
        let (library, lab) = Lab::with_submodule(&[("a.txt", "one\n"), ("b.txt", "one\n")]);
        let lib = lab.main.join("lib");
        lab.git(&["switch", "-q", "-c", "a"]);
        write(&lib, &[(".gitattributes", "*.txt filter=slow\n"), ("a.txt", "two\n"), ("b.txt", "two\n")]);
        lab.commit_in(&lib, "slow to check out");
        lab.commit("another commit of the library");
        lab.git(&["switch", "-q", "main"]);
        lab.git(&["submodule", "--quiet", "update"]);
        lab.git_in(&lib, &["config", "filter.slow.smudge", SLOW]);
        if is_used {
            lab.checkout("b");
            lab.agentree(&["rm", "b"]);
            lab.settle();
        }
        let top = lab.root().join(if is_used { "shop-2" } else { "shop-1" });
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        std::fs::remove_file(top.join("began.log")).unwrap();
        ([library, lab], top)
    }

    #[test]
    fn what_an_interruption_has_left_of_a_submodule_is_deleted_if_nobody_has_worked_there() {
        for (is_used, has_work) in [(false, false), (true, false), (false, true), (true, true)] {
            let ([_library, lab], top) = incomplete_submodule(is_used);
            assert_eq!([read(top.join("lib/a.txt")), read(lab.main.join("lib/a.txt"))], ["two\n", "one\n"]);
            if has_work {
                write(&top, &[("lib/b.txt", "mine\n")]);
            }
            lab.checkout("c");
            lab.settle();
            assert_eq!(top.exists(), has_work, "used: {is_used}: {:?}", lab.list());
            assert!(!has_work || read(top.join("lib/b.txt")) == "mine\n");
        }
    }

    #[test]
    fn a_submodule_of_which_only_a_part_was_copied_is_no_work() {
        for (name, is_work) in [("a.txt", false), ("idea.txt", true)] {
            let (_library, lab) = Lab::with_submodule(&[("a.txt", "one\n"), ("b.txt", "one\n")]);
            let top = lab.root().join("shop-1");
            // We ask for that before the files come.
            let wait = format!("touch '{}' && sleep 60", top.join("began.log").display());
            delay_git(&lab, &format!("case $* in *refs/stash*) {wait};; esac"));
            interrupt(&lab, &["new", "a"], &lab.main, &top);
            std::fs::remove_file(top.join("began.log")).unwrap();
            write(&top, &[(&format!("lib/{name}"), "one\n")]);
            lab.checkout("b");
            lab.settle();
            assert_eq!(top.exists(), is_work, "{name}: {:?}", lab.list());
        }
    }

    /// A project in which only the branch `a` has the submodule `lib`, which was released long ago. Its download takes long:
    /// when git writes the files, or before it has got anything. Then it waits until the directory `first` is gone.
    fn slow_download(has_commits: bool) -> [Lab; 2] {
        let files = [(".gitattributes", "*.txt filter=slow\n"), ("a.txt", "one\n"), ("b/b.txt", "two\n")];
        let (library, lab) = Lab::with_submodule(&files);
        let mut release = library.command("git", &library.main);
        release.env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z").args(["tag", "-a", "-m", "released", "v1"]);
        assert_eq!(say(&mut release).code, 0);
        lab.git(&["branch", "a"]);
        lab.git(&["reset", "-q", "--hard", "HEAD~1"]);
        common::delete(&lab.main.join("lib"));
        common::delete(&lab.main.join(".git/modules"));
        if has_commits {
            lab.git(&["config", "--global", "filter.slow.smudge", SLOW]);
        } else {
            let (root, library) = (lab.root().display(), library.main.display());
            let wait = "mkdir first && touch shop-1/began.log && while [ -e first ]; do sleep 0.02; done";
            let source = format!("cd '{root}'; {wait}; git upload-pack '{library}'");
            write(lab.root(), &[("source.sh", &source)]);
            lab.git(&["config", "--global", "protocol.ext.allow", "always"]);
            let url = format!("url.ext::sh {root}/source.sh .insteadOf");
            lab.git(&["config", "--global", &url, &library.to_string()]);
        }
        [library, lab]
    }

    /// The checkout of the branch in such a project, which has a hook that needs the submodule. The first attempt to prepare
    /// it did not reach the library, and the second one was interrupted.
    fn begun_twice(has_commits: bool) -> ([Lab; 2], PathBuf) {
        let [library, lab] = slow_download(has_commits);
        let hook = format!("[ -e lib/a.txt ] && {}", note("hook"));
        write_program(&lab.main.join(".git/hooks"), "post-checkout", &hook, "");
        let (first, away) = (lab.root().join("first"), library.root().join("away"));
        std::fs::create_dir(&first).unwrap();
        rename(&library.main, &away);
        let (top, said) = new(&lab, "a");
        assert_eq!(said.code, 3, "{}", said.err);
        rename(&away, &library.main);
        std::fs::remove_dir(first).unwrap();
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        std::fs::remove_file(top.join("began.log")).unwrap();
        ([library, lab], top)
    }

    #[test]
    fn a_submodule_whose_download_was_interrupted_comes_with_the_next_attempt() {
        let ([_library, lab], top) = begun_twice(false);
        // Somebody may have begun with it as well.
        let own = lab.main.join(".git/worktrees/shop-1/modules/lib/own");
        std::fs::write(&own, "").unwrap();
        assert_eq!((lab.checkout("a"), read(top.join("lib/b/b.txt"))), (top, "two\n".into()));
        assert!(own.exists());
    }

    #[test]
    fn work_in_a_submodule_in_which_files_are_missing_survives_the_next_attempt() {
        let ([_library, lab], top) = begun_twice(true);
        write(&top, &[("lib/a.txt", "mine\n"), ("lib/new.txt", "")]);
        assert_eq!(lab.checkout("a"), top);
        assert_eq!(["a.txt", "b/b.txt"].map(|name| read(top.join("lib").join(name))), ["mine\n", "two\n"]);
        assert_eq!(lab.git_in(&top.join("lib"), &["status", "--porcelain"]), " M a.txt\n?? new.txt");
    }

    #[test]
    fn a_hook_of_the_project_runs_although_an_attempt_was_interrupted() {
        let ([_library, lab], top) = begun_twice(true);
        assert_eq!(runs(&top, "hook"), 0);
        lab.checkout("a");
        assert_eq!(runs(&top, "hook"), 1);
    }

    #[test]
    fn a_checkout_in_which_a_download_was_interrupted_is_for_the_next_branch() {
        let ([_library, lab], _) = begun_twice(false);
        lab.agentree(&["rm", "a"]);
        lab.settle();
        assert_eq!(read(lab.checkout("a").join("lib/b/b.txt")), "two\n");
        assert_eq!(lab.slots().len(), 1);
    }

    #[test]
    fn a_submodule_whose_download_was_interrupted_comes_with_the_next_checkout() {
        for has_commits in [true, false] {
            let [_library, lab] = slow_download(has_commits);
            let top = lab.root().join("shop-1");
            interrupt(&lab, &["new", "a"], &lab.main, &top);
            std::fs::remove_file(top.join("began.log")).unwrap();
            assert_eq!(read(lab.checkout("a").join("lib/b/b.txt")), "two\n");
            lab.settle();
            assert!(!top.exists(), "commits: {has_commits}: {:?}", lab.list());
        }
    }

    /// If the files of a download disappear, git deletes whatever has come to their place.
    #[test]
    fn a_submodule_that_somebody_is_just_downloading_stays_as_it_is() {
        let [_library, lab] = slow_download(false);
        let top = lab.root().join("shop-1");
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "a"]);
        let mut git = lab.command("git", &top);
        let mut git = start(git.args(["submodule", "--quiet", "update", "--init"]), &top);
        let said = lab.agentree_in(&top, &["adopt"]);
        std::fs::remove_dir(lab.root().join("first")).unwrap();
        assert!(git.wait().unwrap().success(), "{}", said.err);
        assert!(said.code == 3 && said.err.contains("git may still be at work on it"), "{}", said.err);
        assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
        assert_eq!(read(top.join("lib/b/b.txt")), "two\n");
    }

    #[test]
    fn a_checkout_that_somebody_has_deleted_before_it_was_complete_is_forgotten() {
        let (lab, top) = incomplete(false);
        // Git locks a worktree until it is there. Where files are cloned, that takes only a moment.
        write(&lab.main, &[(".git/worktrees/shop-1/locked", "added with --lock\n")]);
        std::fs::remove_dir_all(top).unwrap();
        lab.checkout("a");
        lab.settle();
        assert_eq!(lab.slots().len(), 1);
    }

    #[test]
    fn work_in_a_checkout_in_which_files_are_missing_stays_where_it_is() {
        for is_used in [false, true] {
            let (lab, top) = incomplete(is_used);
            write(&top, &[("idea.txt", "mine")]);
            lab.checkout("c");
            let (next, said) = new(&lab, "a");
            lab.settle();
            assert_eq!(read(top.join("idea.txt")), "mine", "used: {is_used}: {}", said.err);
            assert_eq!(
                (read(next.join("a.txt")), lab.git_in(&next, &["status", "--short", "--branch"])),
                ("two\n".into(), "## a".into())
            );
            assert!(said.err.contains(&format!("was interrupted in {}", top.display())), "{}", said.err);
        }
    }

    #[test]
    fn a_checkout_that_was_left_to_somebody_can_only_be_deleted() {
        let (lab, top) = incomplete(false);
        write(&top, &[("idea.txt", "")]);
        let next = lab.checkout("a");
        for args in [["rm", "shop-1"], ["new", "shop-1"]] {
            let said = lab.agentree_in(&lab.main, &args);
            assert!(said.code == 1 && said.err.contains("agentree rm --purge shop-1"), "{}", said.err);
        }
        lab.agentree(&["rm", "--purge", "shop-1"]);
        lab.settle();
        assert_eq!((top.exists(), lab.git_in(&next, &["branch", "--show-current"])), (false, "a".into()));
    }

    #[test]
    fn ignored_files_in_a_checkout_that_was_not_completed_are_set_aside() {
        let (lab, top) = incomplete(false);
        // Git may not have come to the first one yet.
        write(&top, &[(".gitignore", &read(lab.main.join(".gitignore"))), (".env", "KEY=mine\n")]);
        let (_, said) = new(&lab, "a");
        let words = "files from an interrupted preparation of a are kept for 30 days in ";
        let place = said.err.lines().find_map(|line| line.split_once(words));
        assert_eq!(read(Path::new(place.expect(&said.err).1).join(".env")), "KEY=mine\n");
        lab.settle();
        assert!(!top.exists());
    }

    #[test]
    fn a_checkout_that_was_not_completed_stays_as_long_as_somebody_stands_there() {
        let (lab, top) = incomplete(false);
        let mut visitor = Command::new("sleep").arg("60").current_dir(&top).spawn().unwrap();
        let next = lab.checkout("a");
        lab.settle();
        let is_there = top.exists();
        visitor.kill().unwrap();
        visitor.wait().unwrap();
        assert!(is_there && next != top);
    }

    /// The limit for the size of files stands for any other death while one is written.
    #[test]
    fn git_does_not_show_settings_that_are_not_complete() {
        let lab = shop(&[]);
        let top = lab.root().join("mine");
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
        write(&top, &[(".env", &format!("{SETTINGS}{}", "# a long comment\n".repeat(60_000)))]);
        let adopt = format!("ulimit -f 100; exec '{}' adopt", env!("CARGO_BIN_EXE_agentree"));
        let said = say(lab.command("sh", &top).args(["-c", &adopt]));
        assert_eq!((said.code, lab.git_in(&top, &["status", "--porcelain"])), (-1, String::new()), "{}", said.err);
        assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
        assert!(read(top.join(".env")).starts_with("PORT=20"));
    }

    /// Ends a command when it asks which ports are free.
    fn interrupt_before_ports(lab: &Lab, args: &[&str], dir: &Path) {
        let home = lab.root().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let ports = std::fs::File::create(home.join("lock")).unwrap();
        ports.lock().unwrap();
        // macOS examines a program before its first start, which can take longer than the time that this one gets.
        say(lab.command(env!("CARGO_BIN_EXE_agentree"), dir).arg("--version"));
        let mut child = lab.command(env!("CARGO_BIN_EXE_agentree"), dir).args(args).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn an_adoption_that_ended_before_it_got_ports_begins_again() {
        let lab = shop(&[]);
        let top = lab.root().join("mine");
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
        interrupt_before_ports(&lab, &["adopt"], &top);
        lab.agentree_in(&top, &["adopt"]);
        let settings = read(top.join(".env"));
        assert!(settings.starts_with("PORT=20"), "{settings}");
    }

    #[test]
    fn a_repository_that_was_moved_is_put_in_order_after_an_interruption() {
        let lab = shop(&[]);
        let top = lab.checkout("a");
        let main = lab.root().join("store");
        std::fs::rename(&lab.main, &main).unwrap();
        interrupt_before_ports(&lab, &["ls"], &main);
        lab.agentree_in(&main, &["ls"]);
        let variables = lab.agentree_in(&top, &["env"]).out;
        assert!(variables.contains(&format!("AGENTREE_MAIN='{}'", main.display())), "{variables}");
    }

    #[test]
    fn work_in_a_kept_checkout_survives_an_interrupted_adoption() {
        let lab = shop(&[]);
        let top = lab.checkout("a");
        write(&top, &[("idea.txt", "")]);
        lab.agentree(&["rm", "a"]);
        write(&lab.main, &[("agentree.toml", &setup_of(&["touch began.log && sleep 60"]))]);
        interrupt(&lab, &["adopt"], &top, &top);
        lab.checkout("b");
        lab.settle();
        assert!(top.join("idea.txt").exists());
        assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "a");
    }

    /// The worktree `mine`, after its adoption was interrupted as soon as everything was copied. Its branch does not
    /// ignore all that the main checkout ignores.
    fn half_adopted() -> (Lab, PathBuf) {
        let lab = shop(&[]);
        let (top, main) = (lab.root().join("mine"), lab.main.display());
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
        let tool = format!("#!{main}/.venv/bin/python\n");
        write(&lab.main, &[(".gitignore", ".env\n*.log\n.venv\nsecret.key\n"), ("secret.key", "")]);
        write(&lab.main, &[(".venv/pyvenv.cfg", "home = /usr/bin\n"), (".venv/bin/tool", &tool)]);
        // Git is asked about the files that have arrived.
        delay_git(&lab, "[ ! -e ../mine/secret.key ] || { touch ../mine/began.log && sleep 60; }");
        interrupt(&lab, &["adopt"], &top, &top);
        std::fs::remove_file(top.join("began.log")).unwrap();
        (lab, top)
    }

    #[test]
    fn what_was_copied_before_an_interruption_is_copied_again() {
        let (lab, top) = half_adopted();
        assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
        assert_eq!(read(top.join(".venv/bin/tool")), format!("#!{}/.venv/bin/python\n", top.display()));
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    }

    #[test]
    fn what_was_changed_after_an_interruption_is_set_aside_before_it_is_copied_again() {
        let (lab, top) = half_adopted();
        write(&top, &[("secret.key", "mine"), (".venv/bin/tool", "changed")]);
        let said = lab.agentree_in(&top, &["adopt"]);
        let words = "those that were different are kept for 30 days in ";
        let place = said.err.lines().find_map(|line| line.split_once(words)).map(|(_, place)| Path::new(place));
        let place = place.expect(&said.err);
        assert_eq!(read(place.join("secret.key")), "mine");
        assert_eq!(common::names_in(place), ["secret.key"], "tools can make the rest again");
    }

    #[test]
    fn our_own_changes_to_settings_are_not_set_aside_after_an_interruption() {
        let lab = shop(&[]);
        let top = lab.root().join("mine");
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
        lab.agentree_in(&top, &["adopt"]);
        let settings = read(top.join(".env"));
        assert_ne!(settings, SETTINGS);
        // What is written down until everything that uses the settings is done.
        let mut slot = lab.slots().remove(0);
        slot["arriving"] = vec![".env"].into();
        write(&lab.main, &[(".git/agentree/slots/mine.json", &slot.to_string())]);
        let said = lab.agentree_in(&top, &["adopt"]);
        assert!(!said.err.contains("copied again"), "{}", said.err);
        assert_eq!(read(top.join(".env")), settings);
    }

    #[test]
    fn everything_stays_in_a_worktree_of_somebody_else_although_its_adoption_was_interrupted() {
        for args in [&["rm", "a"][..], &["rm", "--purge", "a"]] {
            let (lab, top) = half_adopted();
            write(&top, &[(".venv/patched.py", "mine")]);
            let files = || lab.git_in(&top, &["ls-files", "--others"]);
            let before = files();
            let said = lab.agentree(args).err;
            assert_eq!(files(), before, "{said}");
            assert!(said.contains("copies from the main checkout may be incomplete there"), "{said}");
        }
    }

    #[test]
    fn a_half_copied_file_is_copied_again_when_agentree_comes_back() {
        let text = "0123456789abcdef".repeat(1000);
        for name in ["secret.key", "data/a.txt"] {
            let (lab, top) = half_adopted();
            write(&lab.main, &[(name, &text), (".gitignore", "secret.key\ndata\n.venv\n")]);
            write(&top, &[(name, &text[..8192]), (".gitignore", "secret.key\ndata\n.venv\n")]);
            lab.agentree(&["rm", "a"]);
            lab.settle();
            let said = lab.agentree_in(&top, &["adopt"]).err;
            assert_eq!(read(top.join(name)).len(), text.len(), "{name}: {said}");
        }
    }

    #[test]
    fn a_submodule_that_came_before_an_interruption_gets_its_ignored_files() {
        let (library, lab) = Lab::with_submodule(&[(".gitignore", ".env\n"), ("lib.txt", "")]);
        lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "other"]);
        lab.commit("another submodule");
        write(&lab.main, &[("lib/.env", "KEY=1\n"), ("agentree.toml", &setup_of(&["exit 1"]))]);
        let (top, _) = new(&lab, "a");
        lab.git_in(&top, &["submodule", "--quiet", "deinit", "--force", "--all"]);
        // When `lib` is there again.
        delay_git(&lab, "case $* in *'-- other') touch began.log && sleep 60;; esac");
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        assert_eq!(read(lab.checkout("a").join("lib/.env")), "KEY=1\n");
    }

    #[test]
    fn a_missing_database_is_not_forgotten_when_a_submodule_comes_before_an_interruption() {
        // In a command of the project, and while git works on the submodule.
        for delay in ["", "case $* in *'-- lib') touch began.log && sleep 60;; esac"] {
            let (_library, lab) = Lab::with_submodule(&[(".gitignore", ".env\n"), ("lib.txt", "")]);
            write(&lab.main, &[(".gitignore", "data\n")]);
            lab.commit("data");
            // Written with a log. As long as its index is a directory, nobody can lock the database.
            let database = format!("SQLite format 3\0\x10\0\x02\x02{}", "\0".repeat(80));
            write(&lab.main, &[("data/a.txt", ""), ("data/dev.db", &database), ("data/dev.db-shm/a", "")]);
            write(&lab.main, &[("lib/.env", "KEY=1\n")]);
            let (top, said) = new(&lab, "a");
            assert!(said.err.contains("dev.db was not copied"), "{}", said.err);
            lab.git_in(&top, &["submodule", "--quiet", "deinit", "--force", "--all"]);
            write(&lab.main, &[("agentree.toml", &setup_of(&["touch began.log && sleep 60"]))]);
            delay_git(&lab, delay);
            interrupt(&lab, &["new", "a"], &lab.main, &top);
            std::fs::remove_dir_all(lab.main.join("data/dev.db-shm")).unwrap();
            assert_eq!(read(lab.checkout("a").join("data/dev.db")), database, "{delay}");
        }
    }

    /// The settings for databases that are directories in `server`, where no two can have the same name. `last` is what is
    /// done at the end to make one.
    fn database_in(server: &Path, last: &str) -> String {
        std::fs::create_dir_all(server).unwrap();
        let place = format!("{}/$AGENTREE_DB", server.display());
        format!("[[database]]\nname = 'shop'\ncreate = 'mkdir {place} && {last}'\ndrop = 'rm -r {place}'\n")
    }

    #[test]
    fn a_database_that_was_not_completed_is_made_again() {
        let lab = shop(&[]);
        let server = lab.root().join("server");
        write(&lab.main, &[("agentree.toml", &database_in(&server, "touch began.log && sleep 60"))]);
        interrupt(&lab, &["new", "a"], &lab.main, &lab.main);
        let last = format!("touch {}/$AGENTREE_DB/row", server.display());
        write(&lab.main, &[("agentree.toml", &database_in(&server, &last))]);
        lab.checkout("a");
        let names = common::names_in(&server);
        assert_eq!((names.len(), common::names_in(&server.join(&names[0]))), (1, vec!["row".to_owned()]));
    }

    #[test]
    fn what_was_written_into_a_database_survives_an_interruption() {
        let lab = shop(&[]);
        let server = lab.root().join("server");
        let database = database_in(&server, "true");
        write(&lab.main, &[("agentree.toml", &(setup_of(&["touch began.log && sleep 60"]) + &database))]);
        interrupt(&lab, &["new", "a"], &lab.main, &lab.root().join("shop-1"));
        let row = server.join(common::names_in(&server).remove(0)).join("row");
        std::fs::write(&row, "").unwrap();
        write(&lab.main, &[("agentree.toml", &database)]);
        lab.checkout("a");
        assert!(row.exists(), "{:?}", common::names_in(&server));
    }

    /// The system may end only the largest program when there is no memory left.
    #[test]
    fn a_database_that_is_completed_after_the_end_of_agentree_stays() {
        let lab = shop(&[]);
        let server = lab.root().join("server");
        write(&lab.main, &[("agentree.toml", &database_in(&server, "touch began.log && sleep 1"))]);
        let mut child = begin(&lab, &["new", "a"], &lab.main, &lab.main);
        child.kill().unwrap();
        child.wait().unwrap();
        // The command goes on and has the lock until its end.
        let lock = std::fs::File::open(lab.main.join(".git/agentree/slots/shop-1.lock")).unwrap();
        lock.lock().unwrap();
        let _ = lock.unlock();
        let row = server.join(common::names_in(&server).remove(0)).join("row");
        std::fs::write(&row, "").unwrap();
        lab.checkout("a");
        assert!(row.exists(), "{:?}", common::names_in(&server));
    }

    #[test]
    fn a_checkout_that_was_almost_given_back_does_not_lose_its_database() {
        let lab = shop(&[]);
        let server = lab.root().join("server");
        // The description of a checkout with many variables is long, so it takes a moment to write that.
        let variables: String = (0..3000).map(|n| format!("V{n} = 'x'\n")).collect();
        write(&lab.main, &[("agentree.toml", &format!("[env]\n{variables}{}", database_in(&server, "true")))]);
        let top = lab.checkout("a");
        write(&top, &[("b.txt", "")]);
        lab.commit_in(&top, "b");
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
        let mut child = command.args(["rm", "a"]).stderr(Stdio::null()).spawn().unwrap();
        // It ends at once when the database appears in the trash, or soon after that.
        let slots = lab.main.join(".git/agentree/slots");
        let is_in_trash = || common::names_in(&slots).iter().any(|name| name.starts_with("shop-1_"));
        while child.try_wait().unwrap().is_none() && !is_in_trash() {}
        let _ = child.kill();
        child.wait().unwrap();
        lab.checkout("a");
        lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
        lab.settle();
        let slot = lab.list().into_iter().find(|slot| slot["name"] == "a").unwrap();
        let name = slot["databases"][0]["name"].as_str().unwrap();
        assert!(server.join(name).exists(), "{name} is gone");
    }

    /// Because of their times, they look like those that the lockfile asks for.
    #[test]
    fn packages_are_installed_again_after_an_interruption() {
        let lab = Lab::new(&[(".gitignore", "node_modules\n*.log\n"), ("yarn.lock", "one")]);
        write(&lab.main, &[("node_modules/a", "")]);
        lab.git(&["switch", "-q", "-c", "a"]);
        write(&lab.main, &[("yarn.lock", "two")]);
        lab.commit("another package");
        lab.git(&["switch", "-q", "main"]);
        let (top, programs) = (lab.root().join("shop-1"), lab.root().join("bin"));
        write_program(&programs, "yarn", "touch -t 203001010000 node_modules/b && touch began.log && sleep 60", "");
        interrupt(&lab, &["new", "a"], &lab.main, &top);
        write_program(&programs, "yarn", "touch node_modules/c", "");
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
        assert_eq!(say(command.args(["new", "a"]).env("PATH", path_with(&programs))).code, 0);
        assert!(top.join("node_modules/b").exists() && top.join("node_modules/c").exists());
    }

    #[test]
    fn an_interrupted_adoption_is_completed() {
        let lab = slow_shop();
        let top = lab.root().join("mine");
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "a"]);
        interrupt(&lab, &["adopt"], &top, &top);
        let settings = read(top.join(".env"));
        assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
        assert_eq!((read(top.join(".env")), runs(&top, "first")), (settings, 1));
    }
}
