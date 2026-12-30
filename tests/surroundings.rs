//! What else a checkout touches: programs, other worktrees, links, submodules, and what happens if agentree is
//! interrupted.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{
    Lab, copy_program, database, delete, library, line, link, names_in, path_with, read, real, rename, say, write,
    write_program,
};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[test]
fn a_command_runs_in_the_checkout_with_its_variables() {
    let lab = Lab::new(&[("package.json", r#"{"scripts": {"dev": "next dev"}}"#)]);
    let words = if cfg!(windows) { ["cmd", "/c", "cd & echo %PORT%"] } else { ["sh", "-c", "pwd; echo $PORT"] };
    let said = lab.agentree(&[&["run", "x", "--"][..], &words].concat());
    let slot = &lab.slots()[0];
    let expected = format!("{}\n{}\n", slot["path"].as_str().unwrap(), slot["base_port"]);
    assert_eq!(said.out.replace("\r\n", "\n").replace(" \n", "\n"), expected);
}

#[test]
fn a_command_starts_in_the_same_directory_as_here() {
    let lab = Lab::new(&[("api/a.txt", "")]);
    let words = if cfg!(windows) { ["cmd", "/c", "cd"] } else { ["sh", "-c", "pwd"] };
    // Where that is the same directory, somebody may have written its name in capital letters.
    for here in ["shop", "SHOP"].map(|name| lab.root().join(name).join("api")).iter().filter(|here| here.exists()) {
        let said = lab.agentree_in(here, &[&["run", "x", "--"][..], &words].concat());
        assert!(Path::new(said.out.trim_end()).ends_with("shop-1/api"), "{}", said.out);
    }
}

#[test]
fn a_command_is_the_one_of_the_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    for (top, name, text) in [(&lab.main, "tool", "main"), (&top, "tool", "x"), (&lab.main, "tool-of-main", "main")] {
        let line = format!("echo {text}");
        for dir in ["scripts", "bin"] {
            write_program(&top.join(dir), name, &line, &line);
        }
    }
    let said = ["tool", "scripts/tool", "tool-of-main", "scripts/tool-of-main"].map(|program| {
        let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
        command.args(["run", "x", "--", program]).env("PATH", path_with(&lab.main.join("bin")));
        say(&mut command).out.trim_end().to_owned()
    });
    assert_eq!(said, ["x", "x", "", ""]);
}

#[test]
fn run_returns_the_code_of_the_command() {
    let lab = Lab::new(&[("a.txt", "")]);
    let words = if cfg!(windows) { ["cmd", "/c", "exit 7"] } else { ["sh", "-c", "exit 7"] };
    let codes = [&["run", "x", "--"][..], &["run", "x", "--rm", "--"]]
        .map(|start| lab.agentree_in(&lab.main, &[start, &words].concat()).code);
    assert_eq!((codes, lab.list().iter().filter(|c| c["state"] == "ready").count()), ([7, 7], 0));
}

#[test]
fn mistakes_in_the_call_have_a_code_of_their_own() {
    let lab = Lab::new(&[("a.txt", "")]);
    let calls = [&["new"][..], &["new", "a", "b"], &["nonsense"], &["ls", "--nonsense"], &["rm"]];
    assert_eq!(calls.map(|args| lab.agentree_in(&lab.main, args).code), [2; 5]);
    // Whoever names a branch would take the answer for one about that.
    assert_eq!([["env", "a"], ["ls", "a"]].map(|args| lab.agentree_in(&lab.main, &args).code), [2; 2]);
}

#[test]
fn a_failed_setup_command_is_reported_and_can_be_repeated() {
    let line = if cfg!(windows) {
        "if not exist ready (echo not yet & exit 1)"
    } else {
        "test -e ready || (echo not yet; exit 1)"
    };
    let lab = Lab::new(&[("agentree.toml", &format!("setup = \"{line}\"\n")), (".gitignore", "ready\n")]);
    let first = lab.agentree_in(&lab.main, &["new", "x"]);
    assert!(first.code == 3 && first.err.contains("not yet"), "{}", first.err);
    write(Path::new(first.out.trim_end()), &[("ready", "")]);
    let second = lab.agentree_in(&lab.main, &["new", "x"]);
    assert_eq!((second.code, second.out), (0, first.out));
}

#[test]
fn details_for_programs_are_complete() {
    let lab = Lab::new(&[("package.json", r#"{"scripts": {"dev": "vite --port 4000"}}"#)]);
    let details: Value = serde_json::from_str(&lab.agentree(&["new", "x", "--json"]).out).unwrap();
    let base = details["ports"][0].as_u64().unwrap();
    assert_eq!((&details["branch"], &details["state"]), (&"x".into(), &"ready".into()));
    assert_eq!(details["url"], format!("http://localhost:{base}"));
    assert_eq!(details["start"][0]["port"], base);
    let from_inside = lab.agentree_in(Path::new(details["path"].as_str().unwrap()), &["url"]);
    assert_eq!(from_inside.out, format!("http://localhost:{base}\n"));
}

#[test]
fn a_worktree_of_another_tool_is_prepared_and_left_in_place() {
    let lab = Lab::new(&[(".gitignore", ".env\nnode_modules\n"), ("a.txt", "")]);
    let settings = "PORT=3000\nAPP=shop\nDATABASE_URL=postgres://localhost:1/$APP\n";
    write(&lab.main, &[(".env", settings), ("node_modules/x/index.js", "1")]);
    let top = lab.root().join("theirs");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    write(&top, &[("node_modules/own.js", "mine")]);
    lab.agentree_in(&top, &["adopt"]);
    assert!(read(top.join(".env")).starts_with("PORT=2"));
    assert_eq!(names_in(&top.join("node_modules")), ["own.js"]);
    lab.agentree(&["rm", "theirs"]);
    lab.settle();
    assert!(top.join("a.txt").exists() && lab.slots().is_empty());
    assert_eq!(read(top.join(".env")), settings);
}

/// On macOS, somebody can also lock the file itself.
#[cfg(unix)]
#[test]
fn settings_that_somebody_has_protected_in_his_own_worktree_stay_as_they_are() {
    use std::os::unix::fs::PermissionsExt;
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("api/a.txt", ""), ("web/a.txt", "")]);
    write(&lab.main, &[("web/.env", "PORT=3000\n")]);
    let top = lab.root().join("theirs");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    write(&top, &[("api/.env", "PORT=4000\n")]);
    let set = |mode| std::fs::set_permissions(top.join("api"), std::fs::Permissions::from_mode(mode)).unwrap();
    set(0o555);
    let said = lab.agentree_in(&top, &["adopt"]);
    set(0o755);
    assert_eq!(read(top.join("api/.env")), "PORT=4000\n");
    assert!(read(top.join("web/.env")).starts_with("PORT=2"), "the others are changed");
    assert!(said.err.contains("api/.env stays as it is, without the ports"), "{}", said.err);
    assert_eq!((said.code, &lab.list()[0]["problems"]), (0, &json!([])), "nothing has failed");
    lab.agentree_in(&top, &["adopt"]);
    assert!(read(top.join("api/.env")).starts_with("PORT=2"), "as soon as it is possible");
}

/// A project with containers in which git does not ignore settings, and a worktree of it that somebody else has made.
fn with_foreign_worktree(ignored: &str) -> (Lab, PathBuf) {
    let lab = Lab::new(&[(".gitignore", ignored), ("compose.yaml", "services: {}\n")]);
    let top = lab.root().join("theirs");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    (lab, top)
}

#[test]
fn settings_that_git_does_not_ignore_stay_as_they_are_in_a_worktree_of_another_tool() {
    let (lab, top) = with_foreign_worktree("");
    write(&top, &[(".env", "KEY=only here\nPORT=3000\n")]);
    let said = lab.agentree_in(&top, &["adopt"]);
    assert_eq!(read(top.join(".env")), "KEY=only here\nPORT=3000\n");
    assert!(said.err.contains("git does not ignore .env, so it stays as it is"), "{}", said.err);
    let variables = lab.agentree_in(&top, &["env"]).out;
    // Compose finds the name of its project in our file.
    assert!(variables.contains("PORT='2") && !variables.contains("COMPOSE_"), "{variables}");
    assert!(read(top.join("compose.override.yml")).contains("\"name\": \"theirs-"));
}

#[test]
fn settings_that_are_not_unicode_stay_as_they_are() {
    let (lab, top) = with_foreign_worktree(".env\n");
    let text = b"# Schl\xfcssel\nKEY=1\nPORT=3000\n";
    std::fs::write(top.join(".env"), text).unwrap();
    std::fs::write(lab.main.join(".env"), text).unwrap();
    for said in [lab.agentree_in(&top, &["adopt"]), lab.agentree(&["new", "x"])] {
        assert_eq!(std::fs::read(Path::new(said.out.trim_end()).join(".env")).unwrap(), text);
        assert!(said.err.contains(".env stays as it is, because it is not UTF-8 text"), "{}", said.err);
    }
}

#[test]
fn new_settings_of_the_main_checkout_are_not_hidden_from_git() {
    let (lab, _) = with_foreign_worktree("");
    write(&lab.main, &[(".env", "PORT=3000\n")]);
    let said = lab.agentree(&["new", "x"]);
    assert_eq!(lab.git(&["status", "--porcelain"]), "?? .env");
    assert!(!Path::new(said.out.trim_end()).join(".env").exists());
    assert!(said.err.contains(".env was not copied, because git neither tracks nor ignores it"), "{}", said.err);
}

#[test]
fn nothing_leads_back_into_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "cache\nlink\noutside\n"), ("a.txt", "")]);
    write(&lab.main, &[("cache/file", "main\n")]);
    link(&lab.main.join("cache"), &lab.main.join("link"));
    let top = lab.checkout("x");
    std::fs::write(top.join("link/file"), "branch\n").unwrap();
    assert_eq!((read(lab.main.join("cache/file")), read(top.join("cache/file"))), ("main\n".into(), "branch\n".into()));
}

/// To some systems, letters of another case mean the same name.
#[test]
fn what_is_shared_stays_as_it_is_even_if_the_configuration_has_another_spelling() {
    let settings = "[files]\nshare = [\"Models\", \"Settings.txt\", \"Conf/local.txt\", \"Target\"]\n";
    let lab = Lab::new(&[(".gitignore", "models\nsettings.txt\nconf\ntarget\n"), ("agentree.toml", settings)]);
    let place = lab.main.join("models").to_str().unwrap().to_owned();
    write(&lab.main, &[("models/list.txt", &place), ("models/run.a", &library(&place))]);
    write(&lab.main, &[("settings.txt", &place), ("conf/local.txt", &place)]);
    write(&lab.main, &[("target/.rustc_info.json", ""), ("target/debug/.fingerprint/a", "")]);
    write(&lab.main, &[("target/debug/incremental/a", "")]);
    let before = State::of(&[&lab.main]);
    lab.checkout("x");
    before.check(&[&lab.main], "new");
}

/// A program writes the path by which it was started.
#[test]
fn paths_through_a_link_lead_into_the_checkout() {
    let lab = Lab::new(&[(".gitignore", ".env\ndata\nlink\n"), ("a.txt", "")]);
    link(lab.root(), &lab.root().join("code"));
    let data = lab.root().join("code/shop/data");
    write(&lab.main, &[("data/a", ""), (".env", &format!("DATA={}\n", data.display()))]);
    link(&data, &lab.main.join("link"));
    let top = lab.checkout("x");
    let setting = read(top.join(".env")).trim_end().replace("DATA=", "");
    assert_eq!(real(Path::new(&setting)), top.join("data"));
    assert_eq!(real(&top.join("link")), top.join("data"));
}

/// A name can have `ü` as one character or as two. The system does not care, but git writes only one, as people do.
#[cfg(target_os = "macos")]
#[test]
fn a_directory_with_letters_of_two_characters_is_the_same_as_with_one() {
    let mut lab = Lab::new(&[(".gitignore", ".env\ndata\n"), ("a.txt", "")]);
    let [two, one] = ["Bu\u{308}ro", "B\u{fc}ro"].map(|name| lab.root().join(name));
    std::fs::create_dir(&two).unwrap();
    std::fs::rename(&lab.main, two.join("shop")).unwrap();
    lab.main = two.join("shop");
    write(&lab.main, &[("data/a", ""), (".env", &format!("DATA={}\n", one.join("shop/data").display()))]);
    let top = lab.checkout("x");
    let setting = read(top.join(".env")).trim_end().replace("DATA=", "");
    assert_eq!(real(Path::new(&setting)), top.join("data"));
    assert_eq!(lab.checkout("x"), top);
    lab.agentree(&["rm", "x"]);
}

/// A copy of its `.git` file would lead to the same branch and the same index, so that a commit in the checkout would
/// change what is checked out in the main one.
#[test]
fn a_worktree_of_another_repository_is_left_out() {
    let lab = Lab::new(&[(".gitignore", "sources/\n"), ("a.txt", "")]);
    let other = lab.root().join("library");
    write(&other, &[("b.txt", "")]);
    lab.git_in(&other, &["init", "-q"]);
    lab.commit_in(&other, "first");
    lab.git_in(&other, &["worktree", "add", "-q", lab.main.join("sources/library").to_str().unwrap()]);
    write(&lab.main, &[("sources/c.txt", "")]);
    let said = lab.agentree(&["new", "x"]);
    assert_eq!(names_in(&Path::new(said.out.trim_end()).join("sources")), ["c.txt"]);
    let note = said.err.lines().any(|line| {
        line.contains("a worktree of another repository") && line.replace('\\', "/").ends_with(": sources/library")
    });
    assert!(note, "{}", said.err);
}

#[test]
fn a_database_behind_a_link_is_copied() {
    let lab = Lab::new(&[(".gitignore", "*.db\n"), ("a.txt", "")]);
    let database = format!("SQLite format 3\0{}", "\0".repeat(100));
    write(lab.root(), &[("shared.db", &database)]);
    link(&lab.root().join("shared.db"), &lab.main.join("dev.db"));
    let copy = lab.checkout("x").join("dev.db");
    assert_eq!(read(&copy), database);
    std::fs::write(&copy, "changed").unwrap();
    assert_eq!(read(lab.root().join("shared.db")), database);
}

/// SQLite takes a log for that of the database beside it, and writes what is in it there.
#[test]
fn a_log_of_the_main_checkout_does_not_get_to_another_database() {
    let usual = (database("of the main checkout"), &["dev.db", "jobs", "whole/dev.db", "whole/jobs"][..]);
    // As long as somebody makes it, only its name tells what it is.
    let empty = (String::new(), &["dev.db", "whole/dev.db"][..]);
    let ways = ["adopted", "adopted by the hook", "kept", "skipped", "tracked"];
    for (way, (of_main, all)) in ways.iter().flat_map(|way| [(*way, &usual), (*way, &empty)]) {
        let fill = |top: &Path, text: &str| all.iter().for_each(|path| write(top, &[(path, text)]));
        let list = |name: &str| format!("[files]\n{name} = {all:?}\n");
        let settings = match way {
            "kept" => list("cache"),
            "skipped" => list("skip"),
            _ => String::new(),
        };
        let rules = "*.db\n*-wal\n*-journal\njobs\nwhole/\n";
        let lab = Lab::new(&[(".gitignore", rules), ("agentree.toml", &settings)]);
        fill(&lab.main, of_main);
        if way == "tracked" {
            lab.git(&["add", "--force", "."]);
            lab.commit("databases");
        }
        let logs = all.iter().flat_map(|path| ["wal", "journal"].map(|end| format!("{path}-{end}")));
        let logs: Vec<String> = logs.collect();
        logs.iter().for_each(|log| write(&lab.main, &[(log, "changes")]));
        let top = match way {
            "adopted" | "adopted by the hook" => {
                let top = lab.main.join(".claude/worktrees/mine");
                lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
                fill(&top, &database("own"));
                let by_hook = || lab.hook("SessionStart", &top, &[]).contains("prepared by agentree");
                assert!(if way == "adopted" { lab.agentree_in(&top, &["adopt"]).code == 0 } else { by_hook() });
                top
            }
            "kept" => {
                let top = lab.checkout("a");
                logs.iter().for_each(|log| drop(std::fs::remove_file(top.join(log))));
                fill(&top, &database("own"));
                lab.agentree(&["rm", "a"]);
                lab.checkout("b")
            }
            _ => lab.checkout("a"),
        };
        let expected = match way {
            "skipped" => None,
            "tracked" => Some(of_main.clone()),
            _ => Some(database("own")),
        };
        for path in *all {
            assert_eq!(std::fs::read_to_string(top.join(path)).ok(), expected, "{way}: {path}");
        }
        let arrived: Vec<&String> = logs.iter().filter(|log| top.join(log).exists()).collect();
        assert!(arrived.is_empty(), "{way}: {arrived:?}");
    }
}

/// Many projects ignore `*.db` and nothing else.
#[test]
fn a_database_comes_with_its_log_although_git_does_not_ignore_that() {
    let lab = Lab::new(&[(".gitignore", "*.db\n")]);
    write(&lab.main, &[("dev.db", &database("")), ("dev.db-wal", "last changes")]);
    assert_eq!(read(lab.checkout("a").join("dev.db-wal")), "last changes");
}

/// Go makes the modules that it has downloaded read-only, and some have databases for their tests.
#[cfg(unix)]
#[test]
fn a_database_that_nobody_can_write_is_copied_like_every_other_file() {
    let lab = Lab::new(&[(".gitignore", ".go/\n")]);
    let module = Path::new(".go/pkg/mod/lib@v1");
    write(&lab.main.join(module), &[("test.db", &database(""))]);
    for (path, mode) in [("test.db", 0o444), ("", 0o555)] {
        let rights = std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(lab.main.join(module).join(path), rights).unwrap();
    }
    let mine = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", mine.to_str().unwrap()]);
    assert_eq!(lab.agentree_in(&mine, &["adopt"]).code, 0);
    for top in [lab.checkout("x"), mine] {
        assert_eq!(read(top.join(module).join("test.db")), database(""));
    }
}

/// Programs make an empty file when they look for a database that is not there, and often the directory for it.
#[test]
fn a_worktree_with_an_empty_database_gets_that_of_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "*.db\ninstance/\n"), ("data/a.txt", "")]);
    let names = ["dev.db", "data/dev.db", "instance/dev.db", "instance/of/shop/dev.db"];
    names.iter().for_each(|name| write(&lab.main, &[(name, &database(name)), ("instance/of/settings", "")]));
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    names.iter().for_each(|name| write(&top, &[(name, "")]));
    std::fs::create_dir(top.join("instance/uploads")).unwrap();
    assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
    assert_eq!(names.map(|name| read(top.join(name))), names.map(database));
    assert!(["of/settings", "uploads"].iter().all(|name| top.join("instance").join(name).exists()));
}

// On Windows, an absolute path does not begin with a slash.
#[cfg(unix)]
#[test]
fn a_tracked_path_to_a_database_in_the_main_checkout_is_reported() {
    for (ignored, place, is_reported) in
        [("*.db\n", "shop", true), ("*.db\n.env\n", "shop", false), ("*.db\n.env\n", "link/shop", false)]
    {
        let lab = Lab::new(&[(".gitignore", ignored)]);
        link(lab.root(), &lab.root().join("link"));
        let env = format!("DATABASE_URL=sqlite:///{}/dev.db\n", lab.root().join(place).display());
        write(&lab.main, &[("dev.db", ""), (".env", &env), ("a.txt", "")]);
        lab.commit("settings");
        let said = lab.agentree(&["new", "x"]).err;
        assert_eq!(said.contains("share the data in SQLite (DATABASE_URL)"), is_reported, "{said}");
    }
}

/// Makes a checkout while the database of the project cannot be copied. After that, it can. Returns the place of the copy.
fn without_database() -> (Lab, PathBuf) {
    let lab = Lab::new(&[(".gitignore", "*.db*\n"), ("a.txt", "")]);
    // Written with a log. Its index would be in a file, not in a directory.
    let database = format!("SQLite format 3\0\x10\0\x02\x02{}{}", "\0".repeat(80), lab.main.display());
    write(&lab.main, &[("data/dev.db", &database), ("data/dev.db-shm/a", "")]);
    let said = lab.agentree_in(&lab.main, &["new", "x"]);
    assert!(said.code == 3 && said.err.contains("dev.db was not copied"), "{}", said.err);
    std::fs::remove_dir_all(lab.main.join("data/dev.db-shm")).unwrap();
    let copy = Path::new(said.out.trim_end()).join("data/dev.db");
    assert!(!copy.exists());
    (lab, copy)
}

/// Locks the database of the project as a program does that writes to it, for as long as the result exists.
fn lock_database(lab: &Lab) -> std::fs::File {
    lock_file(&lab.main.join("data/dev.db-shm"))
}

fn lock_file(path: &Path) -> std::fs::File {
    let index = std::fs::File::options().create(true).truncate(false).write(true).open(path).unwrap();
    // On Linux, the locks of the standard library have nothing to do with those of SQLite.
    #[cfg(unix)]
    {
        let (kind, whence) = (libc::F_WRLCK as _, libc::SEEK_SET as _);
        let all = libc::flock { l_type: kind, l_whence: whence, l_start: 0, l_len: 0, l_pid: 0 };
        // SAFETY: the file is open, and the structure lives until the call returns.
        let result = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&index), libc::F_SETLK, &raw const all) };
        assert_eq!(result, 0);
    }
    #[cfg(windows)]
    index.lock().unwrap();
    index
}

#[test]
fn a_database_that_could_not_be_copied_comes_when_the_preparation_is_repeated() {
    let (lab, copy) = without_database();
    // A program has looked for it.
    std::fs::write(&copy, "").unwrap();
    lab.checkout("x");
    assert_eq!(read(copy), read(lab.main.join("data/dev.db")));
}

#[test]
fn a_database_comes_later_although_its_directory_is_gone() {
    let (lab, copy) = without_database();
    // As `git clean -fd` does it.
    std::fs::remove_dir(copy.parent().unwrap()).unwrap();
    lab.checkout("x");
    assert_eq!(read(copy), read(lab.main.join("data/dev.db")));
}

#[test]
fn a_database_that_somebody_makes_while_ours_is_on_its_way_stays() {
    let (lab, copy) = without_database();
    let lock = lock_database(&lab);
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let mut child = command.args(["new", "x"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // It waits for the lock.
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(&copy, "made here").unwrap();
    drop(lock);
    assert!(child.wait().unwrap().success());
    assert_eq!(read(copy), "made here");
}

/// Nobody has to wait for a program because the main checkout has a server that keeps its database locked.
#[test]
fn a_program_starts_at_once_although_a_database_cannot_be_copied() {
    let (lab, copy) = without_database();
    let run = || {
        let start = Instant::now();
        let said = lab.agentree_in(&lab.main, &[&["run", "x", "--"], &line("true", "exit")[..]].concat());
        (said, start.elapsed())
    };
    let lock = lock_database(&lab);
    let (said, time) = run();
    assert!(said.code == 0 && said.err.contains("dev.db was not copied"), "{}", said.err);
    drop(lock);
    let (said, usual) = run();
    assert!(copy.exists(), "{}", said.err);
    // To wait for the lock takes five seconds.
    assert!(time < usual + Duration::from_secs(4), "{time:?} instead of {usual:?}");
}

/// As long as a browser runs, it keeps those of a profile locked.
#[cfg(unix)]
#[test]
fn a_locked_database_without_a_usual_name_is_copied_nevertheless() {
    let lab = Lab::new(&[(".gitignore", "profile/\n")]);
    write(&lab.main, &[("profile/History", &database("visits")), ("profile/History-journal", "")]);
    let _lock = lock_file(&lab.main.join("profile/History"));
    assert_eq!(read(lab.checkout("x").join("profile/History")), database("visits"));
}

#[cfg(unix)]
#[test]
fn a_database_that_cannot_be_written_is_not_forgotten() {
    use std::os::unix::fs::PermissionsExt;
    let (lab, copy) = without_database();
    let allow = |mode| std::fs::set_permissions(copy.parent().unwrap(), PermissionsExt::from_mode(mode)).unwrap();
    allow(0o555);
    let said = lab.agentree_in(&lab.main, &["new", "x"]);
    allow(0o755);
    assert!(said.code == 3 && said.err.contains("dev.db was not copied"), "{}", said.err);
    lab.checkout("x");
    assert_eq!(read(copy), read(lab.main.join("data/dev.db")));
}

/// The worktree `mine`, after its adoption was interrupted when it had copied one database and waited for the other.
fn half_adopted() -> (Lab, PathBuf) {
    let lab = Lab::new(&[(".gitignore", "*.db\n"), ("data/a.txt", "")]);
    write(
        &lab.main,
        &[("data/dev.db", &database("dev").replace("\x01\x01", "\x02\x02")), ("data/a.db", &database("a"))],
    );
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    let lock = lock_database(&lab);
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &top);
    let mut child = command.arg("adopt").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let start = Instant::now();
    while names_in(&top.join("data")) != [".agentree-part-dev.db", "a.db", "a.txt", "dev.db"] {
        assert!(start.elapsed() < Duration::from_secs(20), "{:?}", names_in(&top.join("data")));
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    drop(lock);
    (lab, top)
}

#[test]
fn a_part_of_a_database_is_not_shown_and_goes_when_the_preparation_is_repeated() {
    let (lab, top) = half_adopted();
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    let said = lab.agentree_in(&top, &["adopt"]);
    assert!(said.code == 0 && !said.err.contains("copied again"), "{}", said.err);
    assert_eq!(names_in(&top.join("data")), ["a.db", "a.txt", "dev.db"]);
    assert_eq!(read(top.join("data/dev.db")), read(lab.main.join("data/dev.db")));
}

#[test]
fn parts_of_a_database_go_together_with_agentree() {
    let (lab, top) = half_adopted();
    lab.agentree(&["rm", "mine"]);
    assert_eq!(names_in(&top.join("data")), ["a.db", "a.txt", "dev.db"]);
}

#[test]
fn changes_after_an_interruption_are_set_aside_together_with_their_database() {
    let (lab, top) = half_adopted();
    write(&top, &[("data/a.db-wal", "TYPED IN")]);
    let said = lab.agentree_in(&top, &["adopt"]);
    let place =
        said.err.lines().find_map(|line| line.split_once(" for 30 days in ")).map(|(_, place)| Path::new(place));
    assert_eq!(names_in(&place.expect(&said.err).join("data")), ["a.db", "a.db-wal"]);
    assert!(!top.join("data/a.db-wal").exists() && read(top.join("data/a.db")) == database("a"));
}

#[test]
fn a_database_in_a_submodule_comes_later_as_well() {
    let library = Lab::new(&[(".gitignore", "*.db*\n"), ("a.txt", "")]);
    let lab = Lab::new(&[("a.txt", "")]);
    let url = library.main.to_str().unwrap();
    lab.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", url, "lib"]);
    lab.commit("submodule");
    let database = format!("SQLite format 3\0\x10\0\x02\x02{}", "\0".repeat(80));
    write(&lab.main, &[("lib/dev.db", &database), ("lib/dev.db-shm/a", "")]);
    let said = lab.agentree_in(&lab.main, &["new", "x"]);
    let copy = Path::new(said.out.trim_end()).join("lib/dev.db");
    assert_eq!((said.code, copy.exists()), (3, false), "{}", said.err);
    std::fs::remove_dir_all(lab.main.join("lib/dev.db-shm")).unwrap();
    lab.checkout("x");
    assert_eq!(read(copy), database);
}

#[test]
fn a_database_that_is_copied_later_is_named_if_it_leads_to_the_main_checkout() {
    let (lab, _) = without_database();
    let said = lab.agentree(&["new", "x"]).err.replace('\\', "/");
    let is_note = |line: &str| line.contains("may change files there") && line.ends_with(": data/dev.db");
    assert!(said.lines().any(is_note), "{said}");
}

/// Such as the directory in which MLflow keeps the results of an experiment. In front of the first value of a row are the
/// kinds of all values, which can look like a tab or a quote, and behind a value is the next one. What was written last may
/// only be in the log. Databases among build results belong to a build tool.
#[test]
fn a_database_with_paths_to_the_main_checkout_is_named() {
    let lab = Lab::new(&[(".gitignore", "*.db*\nbuild\n"), ("a.txt", "")]);
    let (start, top) = (format!("SQLite format 3\0{}", "\0".repeat(100)), lab.main.display());
    let (runs, log) = (format!("{start}\t{top}/results1active"), format!("'{top}active"));
    write(&lab.main, &[("runs.db", &runs), ("tops.db", &start), ("tops.db-wal", &log), ("build/runs.db", &runs)]);
    let said = lab.agentree(&["new", "x"]).err;
    let notes: Vec<&str> = said.lines().filter(|line| line.contains("lead to the main checkout")).collect();
    let both = ["skip: runs.db and tops.db", "skip: tops.db and runs.db"];
    assert!(matches!(notes[..], [note] if both.iter().any(|names| note.ends_with(names))), "{said}");
}

/// What agentree says about the copied database when it makes a checkout for the branch.
fn note_about_database(lab: &Lab, branch: &str) -> String {
    let said = lab.agentree(&["new", branch]).err;
    let is_about_database = |line: &&str| line.contains("copied database") || line.contains("database was copied");
    said.lines().filter(is_about_database).map(str::trim).collect()
}

#[test]
fn differences_between_a_branch_and_the_copied_database_are_named() {
    let lab = Lab::new(&[(".gitignore", "*.db\n"), ("migrations/1.sql", "")]);
    write(&lab.main, &[("dev.db", &format!("SQLite format 3\0{}", "\0".repeat(100)))]);
    lab.git(&["branch", "old"]);
    lab.git(&["switch", "-q", "-c", "ahead"]);
    write(&lab.main, &[("migrations/3.sql", "")]);
    lab.commit("a migration that only this branch has");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("migrations/2.sql", "")]);
    lab.commit("a migration that the main checkout has");

    assert_eq!(note_about_database(&lab, "fresh"), "");
    let unknown = note_about_database(&lab, "old");
    assert!(unknown.ends_with("changes that this branch does not know: 2.sql"), "{unknown}");
    let both = note_about_database(&lab, "ahead");
    assert!(both.contains("does not know: 2.sql") && both.ends_with("these migrations of the branch: 3.sql"), "{both}");
    // As long as one of the commands fails, nobody has brought the database up to date.
    write(&lab.main, &[("agentree.toml", "setup = 'git rev-parse --verify refs/heads/ready'\n")]);
    let again = lab.agentree_in(&lab.main, &["new", "ahead"]);
    assert!(again.code == 3 && again.err.contains("of the branch: 3.sql"), "{}", again.err);
    lab.git(&["branch", "ready"]);
    let set_up = note_about_database(&lab, "ahead");
    assert!(set_up.ends_with("does not know: 2.sql"), "{set_up}");
    assert!(!lab.slots().iter().any(|slot| slot.to_string().contains("3.sql")), "somebody who comes later is told");
}

#[test]
fn a_database_that_is_not_copied_is_not_compared_with_the_branch() {
    let lab = Lab::new(&[(".gitignore", "*.db*\n"), ("agentree.toml", "files.skip = ['dev.db']\n"), ("a.txt", "")]);
    write(&lab.main, &[("dev.db", &database("")), ("dev.db-wal", "")]);
    lab.git(&["branch", "old"]);
    write(&lab.main, &[("migrations/1.sql", "")]);
    lab.commit("a migration that the main checkout has");
    assert_eq!(note_about_database(&lab, "old"), "");
}

#[test]
fn another_schema_than_that_of_the_copied_database_is_named() {
    let lab = Lab::new(&[(".gitignore", "*.db\n"), ("prisma/schema.prisma", "")]);
    write(&lab.main, &[("dev.db", &format!("SQLite format 3\0{}", "\0".repeat(100)))]);
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[("prisma/schema.prisma", "model A {}")]);
    lab.commit("schema");
    lab.git(&["switch", "-q", "main"]);
    let note = note_about_database(&lab, "x");
    assert!(note.replace('\\', "/").ends_with("did not have the prisma/schema.prisma of the branch"), "{note}");
}

/// Runs agentree for a project with settings for direnv. Returns the checkout, what direnv was told there, and what
/// agentree said.
fn orders_to_direnv(lab: &Lab, dir: &Path, args: &[&str]) -> (PathBuf, String, String) {
    let programs = lab.root().join("bin");
    write_program(&programs, "direnv", "echo $1 > told", "echo %1>told");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), dir);
    command.args(args).env("PATH", path_with(&programs)).env("XDG_DATA_HOME", lab.root().join("data"));
    let said = say(&mut command);
    let top = PathBuf::from(said.out.trim_end());
    let told = std::fs::read_to_string(top.join("told")).unwrap_or_default();
    let _ = std::fs::remove_file(top.join("told"));
    (top, told.trim().to_owned(), said.err)
}

/// Lets the user allow the settings for direnv in the main checkout.
fn allow_settings(lab: &Lab) {
    let file = lab.main.join(".envrc");
    record_for_direnv(lab, "allow", &format!("{}\n{}", file.display(), read(&file)));
}

/// Lets the user forbid the settings for direnv in a checkout, whatever is in them.
fn deny_settings(lab: &Lab, top: &Path) {
    record_for_direnv(lab, "deny", &format!("{}\n", top.join(".envrc").display()));
}

fn record_for_direnv(lab: &Lab, kind: &str, about: &str) {
    let name: String = sha2::Sha256::digest(about).iter().map(|byte| format!("{byte:02x}")).collect();
    write(&lab.root().join("data"), &[(&format!("direnv/{kind}/{name}"), "")]);
}

#[test]
fn settings_for_direnv_are_allowed_if_the_user_allows_those_of_the_main_checkout() {
    let lab = Lab::new(&[(".envrc", "export A=1\n")]);
    assert_eq!(orders_to_direnv(&lab, &lab.main, &["new", "x"]).1, "");
    allow_settings(&lab);
    assert_eq!(orders_to_direnv(&lab, &lab.main, &["new", "y"]).1, "allow");
}

#[test]
fn settings_for_direnv_stay_forbidden_if_the_user_has_done_that() {
    let lab = Lab::new(&[(".envrc", "export A=1\n")]);
    allow_settings(&lab);
    let (top, told, _) = orders_to_direnv(&lab, &lab.main, &["new", "x"]);
    assert_eq!(told, "allow");
    deny_settings(&lab, &top);
    assert_eq!(orders_to_direnv(&lab, &top, &["adopt"]).1, "");
    deny_settings(&lab, &lab.main);
    assert_eq!(orders_to_direnv(&lab, &lab.main, &["new", "y"]).1, "");
}

#[test]
fn settings_for_direnv_that_lead_to_the_main_checkout_are_left_to_the_user() {
    let lab = Lab::new(&[(".envrc", "export PORT=3000\n")]);
    allow_settings(&lab);
    let (_, told, said) = orders_to_direnv(&lab, &lab.main, &["new", "x"]);
    assert_eq!(told, "");
    assert!(said.contains("if you allow it, direnv gives programs the ports"), "{said}");
}

#[test]
fn settings_for_direnv_that_load_a_file_which_leads_to_the_main_checkout_are_left_to_the_user() {
    for (settings, expected) in [
        ("dotenv\n", ""),
        ("source_env_if_exists .env\n", ""),
        ("dotenv .\n", ""),
        ("PATH_add bin\n", "allow"),
        ("# like .env\ndotenv_if_exists .env.local\n", "allow"),
    ] {
        let port = "PORT=3000\n";
        let lab =
            Lab::new(&[(".envrc", settings), (".dev.vars", port), (".env", port), (".gitignore", ".env.local\n")]);
        // The file for this machine alone changes nothing about that.
        write(&lab.main, &[(".env.local", port)]);
        allow_settings(&lab);
        write_program(&lab.root().join("bin"), "docker", "echo {}", "echo {}");
        let (top, told, _) = orders_to_direnv(&lab, &lab.main, &["new", "x"]);
        assert_eq!(told, expected, "{settings}");
        // After this change, agentree plans nothing but the containers.
        write(&top, &[("compose.yaml", "services: {}\n")]);
        assert_eq!(orders_to_direnv(&lab, &lab.main, &["new", "x"]).1, expected, "{settings}");
    }
}

#[test]
fn a_command_that_somebody_has_added_to_the_settings_for_direnv_is_left_to_the_user() {
    let lab = Lab::new(&[(".gitignore", ".env*\n"), ("compose.yaml", "services: {}\n")]);
    let place = format!("export PORT=3000 PLACE='{}'\n", lab.main.display());
    write(&lab.main, &[(".envrc", &format!("export COMPOSE_PROJECT_NAME=\"shop-$USER\"\n{place}"))]);
    allow_settings(&lab);
    let (top, told, _) = orders_to_direnv(&lab, &lab.main, &["new", "x"]);
    assert_eq!(told, "allow");
    let ours = read(top.join(".envrc"));
    for edited in [
        format!("{ours}echo a command\n"),
        ours.replace("\nexport PORT", "; echo a command\nexport PORT"),
        format!("{ours}export COMPOSE_FILE=\"$(echo a command)/agentree-compose.yaml\"\n"),
    ] {
        write(&top, &[(".envrc", &edited)]);
        assert_eq!(orders_to_direnv(&lab, &top, &["adopt"]).1, "", "{edited}");
    }
    write(&top, &[(".envrc", &ours)]);
    assert_eq!(orders_to_direnv(&lab, &top, &["adopt"]).1, "allow");
}

#[test]
fn settings_for_direnv_are_left_to_the_user_if_an_agent_may_be_in_a_sandbox() {
    let sandbox = (".claude/settings.json", r#"{"sandbox": {"enabled": true}}"#);
    let lab = Lab::new(&[(".envrc", "export A=1\n")]);
    lab.git(&["switch", "-q", "-c", "with-sandbox"]);
    write(&lab.main, &[sandbox]);
    lab.commit("sandbox");
    lab.git(&["switch", "-q", "main"]);
    allow_settings(&lab);
    let programs = lab.root().join("bin");
    write_program(&programs, "direnv", "echo $1 > told", "echo %1>told");
    let (path, data) = (path_with(&programs), lab.root().join("data"));
    let variables = [("PATH", Path::new(&path)), ("XDG_DATA_HOME", &data)];
    let is_allowed = |name: &str| {
        let event = json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": name });
        Path::new(lab.hook_with(&event, &variables).out.trim_end()).join("told").exists()
    };
    assert!(is_allowed("x") && !is_allowed("with-sandbox"));
    write(&lab.main, &[sandbox]);
    assert!(!is_allowed("y"));
}

#[test]
fn settings_for_direnv_are_left_to_the_user_if_the_path_of_the_checkout_contains_a_command() {
    let lab = Lab::new(&[(".gitignore", ".envrc\n")]);
    write(&lab.main, &[(".envrc", &format!("export PLACE={}\n", lab.main.display()))]);
    allow_settings(&lab);
    for (name, expected) in [("feature_1", "allow"), ("$(echo)", "")] {
        let top = lab.root().join(name);
        lab.git(&["worktree", "add", "-q", "--detach", top.to_str().unwrap()]);
        assert_eq!(orders_to_direnv(&lab, &top, &["adopt"]).1, expected);
    }
}

#[test]
fn links_that_lead_out_of_the_checkout_are_named() {
    let lab = Lab::new(&[(".gitignore", "uploads\ncache\nlink\n.env\n"), ("a.txt", "")]);
    write(lab.root(), &[("files/a", ""), ("secrets.env", "KEY=1\n"), ("shop/cache/a", "")]);
    link(&lab.root().join("files"), &lab.main.join("uploads"));
    link(&lab.main.join("cache"), &lab.main.join("link"));
    link(&lab.root().join("secrets.env"), &lab.main.join(".env"));
    let said = lab.agentree(&["new", "x"]).err;
    let notes: Vec<&str> = said.lines().filter(|line| line.contains("leads out")).collect();
    assert!(notes.len() == 1 && notes[0].ends_with("leads out: uploads"), "{said}");
}

#[test]
fn submodules_are_there_and_belong_to_the_checkout() {
    let library = Lab::new(&[("lib.txt", "1\n")]);
    let lab = Lab::new(&[("a.txt", "")]);
    let url = library.main.to_str().unwrap();
    lab.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", url, "lib"]);
    lab.commit("submodule");
    let top = lab.checkout("x");
    write(&top, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&top.join("lib"), "work in the submodule");
    assert_eq!(read(lab.main.join("lib/lib.txt")), "1\n");
    assert_eq!(lab.git(&["status", "--porcelain"]), "");
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M lib");
}

#[test]
fn an_interrupted_checkout_is_cleared_away() {
    let lab = Lab::new(&[(".gitignore", "node_modules\n"), ("a.txt", "")]);
    for n in 0..40 {
        for m in 0..50 {
            write(&lab.main, &[(&format!("node_modules/p{n}/f{m}.js"), "x")]);
        }
    }
    let program = env!("CARGO_BIN_EXE_agentree");
    for delay in [2, 5, 9, 14, 20, 30, 45] {
        let mut child = lab.command(program, &lab.main);
        let child = child.args(["new", "x"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = child.spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let top = lab.checkout("x");
    assert_eq!(names_in(&top.join("node_modules")).len(), 40);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    // The last one may have been killed when its checkout was ready, but before it had the others cleared away.
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    lab.verify();
}

/// A repository with a hook that git runs after it has checked something out. Its output goes to the file `from-hook`.
fn with_hook(line: &str) -> Lab {
    let lab = Lab::new(&[("a.txt", "")]);
    let hook = format!("#!/bin/sh\n{line} > from-hook\n");
    write(&lab.main, &[(".git/hooks/post-checkout", &hook), (".git/info/exclude", "from-hook\n")]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = lab.main.join(".git/hooks/post-checkout");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    lab
}

fn with_agentree_as_hook(args: &str) -> Lab {
    let program = std::path::absolute(env!("CARGO_BIN_EXE_agentree")).unwrap();
    with_hook(&format!("'{}' {args}", program.display().to_string().replace('\\', "/")))
}

#[test]
fn agentree_can_be_called_from_a_hook_of_git() {
    let lab = with_agentree_as_hook("url");
    assert!(read(lab.checkout("x").join("from-hook")).starts_with("http://localhost:"));
}

/// All checkouts share them, and tools such as pre-commit and nbstripout write the path of the checkout they run in.
#[test]
fn hooks_and_filters_that_were_installed_in_a_checkout_outlive_it() {
    let ways =
        [(false, &["rm", "x"][..]), (false, &["rm", "--purge", "x"]), (true, &["rm", "x"]), (false, &["new", "y"])];
    for (reuses_paths, command) in ways {
        let lab = Lab::new(&[(".gitignore", ".venv\n"), ("agentree.toml", &format!("reuse-paths = {reuses_paths}\n"))]);
        if reuses_paths {
            write(&lab.main, &[(".venv/python", "")]);
        }
        let program = |top: &Path| top.join(".venv").join("python").display().to_string();
        let top = lab.checkout("x");
        let own = program(&top);
        write(&lab.main, &[(".git/hooks/pre-commit", &format!("exec '{own}' -mpre_commit\n"))]);
        let filter = |program: &str| ["one", "two"].map(|word| format!("'{program}' {word}"));
        filter(&own).iter().for_each(|value| drop(lab.git(&["config", "--add", "filter.x.clean", value])));
        if command[0] == "new" {
            delete(&top);
        }
        assert_eq!(lab.agentree(command).code, 0);
        lab.settle();
        let expected = program(&lab.main);
        assert_eq!(read(lab.main.join(".git/hooks/pre-commit")), format!("exec '{expected}' -mpre_commit\n"));
        assert_eq!(lab.git(&["config", "--get-all", "filter.x.clean"]), filter(&expected).join("\n"));
    }
}

/// As in the sandbox of an agent.
#[cfg(unix)]
#[test]
fn a_branch_whose_directory_is_gone_gets_another_one_even_if_the_hooks_of_git_cannot_be_written() {
    for is_deleted_with_git in [false, true] {
        let lab = Lab::new(&[("a.txt", "")]);
        let (top, hooks) = (lab.checkout("x"), lab.main.join(".git/hooks"));
        let hook = |top: &Path| format!("exec '{}' -mpre_commit\n", top.join("python").display());
        write(&hooks, &[("pre-commit", &hook(&top))]);
        if is_deleted_with_git {
            lab.git(&["worktree", "remove", "--force", top.to_str().unwrap()]);
        } else {
            delete(&top);
        }
        let set_mode =
            |mode| std::fs::set_permissions(&hooks, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        set_mode(0o555);
        lab.checkout("x");
        set_mode(0o755);
        // Whoever comes next leads the hook back.
        lab.checkout("y");
        assert_eq!(read(hooks.join("pre-commit")), hook(&lab.main));
    }
}

/// The main checkout may have the same program without the tool, and then every commit would fail.
#[test]
fn hooks_that_lead_to_a_checkout_in_use_or_to_a_worktree_of_the_user_stay() {
    let lab = Lab::new(&[("a.txt", "")]);
    write(&lab.main, &[("python", "")]);
    let theirs = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", theirs.to_str().unwrap()]);
    let filter = format!("'{}' clean", theirs.join("python").display());
    lab.git(&["config", "filter.x.clean", &filter]);
    assert_eq!(lab.agentree_in(&theirs, &["adopt"]).code, 0);
    assert_eq!(lab.git(&["config", "filter.x.clean"]).trim_end(), filter);
    for top in [lab.checkout("x"), theirs] {
        let hook = format!("exec '{}' -mpre_commit\n", top.join("python").display());
        write(&lab.main, &[(".git/hooks/pre-commit", &hook)]);
        assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
        lab.checkout("y");
        assert_eq!(lab.agentree(&["rm", "y"]).code, 0);
        lab.settle();
        assert_eq!(read(lab.main.join(".git/hooks/pre-commit")), hook);
    }
}

#[test]
fn a_hook_that_a_setup_command_installs_leads_to_the_main_checkout_if_the_tool_is_there() {
    let setup = if cfg!(windows) {
        r"echo exec '%CD%\tool'> ..\shop\.git\hooks\pre-commit"
    } else {
        "echo \"exec '$PWD/tool'\" > ../shop/.git/hooks/pre-commit"
    };
    let lab = Lab::new(&[(".gitignore", "tool\n"), ("agentree.toml", &format!("setup = '''{setup}'''\n"))]);
    let leads_to = |top: &Path| {
        let hook = read(lab.main.join(".git/hooks/pre-commit"));
        assert_eq!(hook.trim_end(), format!("exec '{}'", top.join("tool").display()));
    };
    leads_to(&lab.checkout("x"));
    let of_another_tool = lab.root().join("z");
    lab.git(&["worktree", "add", "-q", of_another_tool.to_str().unwrap()]);
    let adopt = || assert_eq!(lab.agentree_in(&of_another_tool, &["adopt"]).code, 0);
    adopt();
    leads_to(&of_another_tool);
    write(&lab.main, &[("tool", "")]);
    // The command does not run again, and what it has installed there is still ours.
    adopt();
    leads_to(&lab.main);
    lab.checkout("y");
    leads_to(&lab.main);
}

/// Otherwise it would change the environment that is active in the main checkout.
#[test]
fn a_hook_of_git_gets_the_environment_of_the_checkout() {
    let lab = with_hook("echo $AGENTREE_PORT $VIRTUAL_ENV");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "x"]).env("VIRTUAL_ENV", lab.main.join(".venv")));
    let top = Path::new(said.out.trim_end());
    let expected = format!("{} {}\n", lab.slots()[0]["base_port"], top.join(".venv").display());
    assert_eq!(read(top.join("from-hook")).replace('/', "\\"), expected.replace('/', "\\"));
}

/// Version 2.36 was the first one with a command for hooks.
#[cfg(unix)]
#[test]
fn a_hook_of_git_runs_with_a_git_that_has_no_command_for_hooks() {
    let lab = with_hook("echo $# $3 $AGENTREE_PORT");
    let old_git = r#"case " $* " in *" hook "*) echo "git: 'hook' is not a git command" >&2; exit 1 ;; esac
        PATH=${PATH#*:}
        exec git "$@""#;
    let bin = lab.root().join("bin");
    write_program(&bin, "git", old_git, "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "x"]).env("PATH", path_with(&bin)));
    let expected = format!("3 1 {}\n", lab.slots()[0]["base_port"]);
    assert_eq!((said.code, read(Path::new(said.out.trim_end()).join("from-hook"))), (0, expected), "{}", said.err);
}

#[test]
fn a_hook_of_git_that_prepares_every_worktree_does_not_wait_for_itself() {
    let lab = with_agentree_as_hook("adopt");
    let top = lab.checkout("x");
    assert_eq!(read(top.join("from-hook")).trim_end(), top.to_str().unwrap());
    lab.git(&["worktree", "add", "-q", "../mine"]);
    let names: Vec<_> = lab.list().iter().map(|slot| slot["name"].clone()).collect();
    assert_eq!(names, ["mine", "x"]);
}

#[test]
fn checkouts_survive_a_move_of_the_whole_directory() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "work")]);
    let moved = lab.root().join("moved");
    rename(&lab.main, &moved);
    let said = lab.agentree_in(&moved, &["new", "x"]);
    rename(&moved, &lab.main);
    assert_eq!((said.code, PathBuf::from(said.out.trim_end())), (0, top.clone()), "{}", said.err);
    assert_eq!(read(top.join("a.txt")), "work");
}

/// Starts a program in a directory so that it goes on when the program that has started it is gone. Returns its input.
fn leave_running(lab: &Lab, dir: &Path, program: &str, args: &str) -> ChildStdin {
    let line = if cfg!(windows) {
        format!("start /b \"\" \"{program}\" {args}")
    } else {
        format!("exec 3<&0; '{program}' {args} <&3 &")
    };
    let mut command = lab.command(if cfg!(windows) { "cmd" } else { "sh" }, dir);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::raw_arg(&mut command, format!("/s /c \"{line}\""));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let leave_terminal = || {
            // SAFETY: a plain system call, which is allowed between fork and exec.
            unsafe { libc::setsid() };
            Ok(())
        };
        // SAFETY: see above; nothing else happens in there.
        unsafe { command.args(["-c", &line]).pre_exec(leave_terminal) };
    }
    let mut starter = command.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let input = starter.stdin.take().unwrap();
    starter.wait().unwrap();
    // It takes a moment until it runs its own program.
    std::thread::sleep(Duration::from_millis(300));
    input
}

/// Whether a program from above is still running. It ends when it reads this.
fn is_running(input: &mut ChildStdin) -> bool {
    input.write_all(b"\n").is_ok()
}

/// Options for a copy of this program, so that it does what the words behind them say.
const PLAY: &str = "play --exact --ignored";

/// The programs of the next tests. They end when they can read something. A file next to them says that they have begun,
/// and on which port they listen.
#[test]
#[ignore = "other tests start it"]
fn play() {
    let words: Vec<String> = std::env::args().skip_while(|word| word != "--ignored").skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let listener = words.starts_with(&["listen"]).then(listen);
    let port = listener.as_ref().map_or(0, |listener| listener.local_addr().unwrap().port());
    // Only a copy of the program goes on to listen, as in the tests of some web servers.
    // SAFETY: a plain system call. The copy does nothing but wait for its end.
    #[cfg(unix)]
    let _listener = listener.filter(|_| !words.ends_with(&["apart"]) || unsafe { libc::fork() } == 0);
    #[cfg(unix)]
    if words.ends_with(&["on"]) {
        // SAFETY: a plain system call.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    let mut child = None;
    match words[..] {
        [] => return,
        #[cfg(unix)]
        ["listen", "and", "leave"] => {
            extern "C" fn leave(_: libc::c_int) {
                // SAFETY: see above. This is allowed here.
                unsafe { libc::chdir(c"/".as_ptr()) };
            }
            // SAFETY: the function above does nothing that is forbidden when a signal interrupts the program.
            unsafe { libc::signal(libc::SIGTERM, leave as *const () as libc::sighandler_t) };
        }
        // It ends at once if the one that has started it is gone before that, or if it is told to end once more.
        #[cfg(unix)]
        [_, "and", "save", ..] => {
            static IS_ASKED: AtomicBool = AtomicBool::new(false);
            extern "C" fn note(_: libc::c_int) {
                IS_ASKED.store(true, Ordering::Relaxed);
                // SAFETY: see above. This is allowed here.
                unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
            }
            // SAFETY: see above.
            unsafe { libc::signal(libc::SIGTERM, note as *const () as libc::sighandler_t) };
            std::thread::spawn(|| {
                while !IS_ASKED.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_secs(1));
                std::fs::write(std::env::current_exe().unwrap().with_extension("saved"), "").unwrap();
                std::process::exit(0);
            });
        }
        // It ends together with what it has started, and passes on that it was told to end.
        #[cfg(unix)]
        [_, "with", program, ref args @ ..] => {
            static STARTED: AtomicI32 = AtomicI32::new(0);
            extern "C" fn pass_on(signal: libc::c_int) {
                // SAFETY: see above. This is allowed here.
                unsafe { libc::kill(STARTED.load(Ordering::Relaxed), signal) };
            }
            let mut started = Command::new(program).args(args).spawn().unwrap();
            STARTED.store(started.id().cast_signed(), Ordering::Relaxed);
            // SAFETY: see above.
            unsafe { libc::signal(libc::SIGTERM, pass_on as *const () as libc::sighandler_t) };
            std::thread::spawn(move || {
                started.wait().unwrap();
                std::process::exit(0);
            });
        }
        #[cfg(unix)]
        ["show", dir, line] => child = Some(show(Command::new("sh").args(["-c", line]).current_dir(dir))),
        // Types a line in a shell, and waits until that has led to a question.
        #[cfg(unix)]
        ["ask", dir, line] => {
            let shell = child.insert(show(Command::new("sh").current_dir(dir)));
            let terminal = shell.stdin.as_mut().unwrap();
            writeln!(terminal, "{line}").unwrap();
            let terminal = std::os::fd::AsFd::as_fd(terminal).try_clone_to_owned().unwrap();
            BufReader::new(std::fs::File::from(terminal)).skip_until(b':').unwrap();
        }
        ["start", dir, program, ref args @ ..] => {
            child = Some(Command::new(program).args(args).current_dir(dir).stdin(Stdio::piped()).spawn().unwrap());
        }
        // The same with another copy of this program.
        ["lead", program, ref role @ ..] => {
            child = Some(Command::new(program).args(PLAY.split(' ')).args(role).stdin(Stdio::piped()).spawn().unwrap());
        }
        _ => {}
    }
    std::fs::write(std::env::current_exe().unwrap().with_extension("ready"), port.to_string()).unwrap();
    if words.ends_with(&["alone"]) {
        // It does not notice that the one is gone that has started it.
        std::thread::sleep(Duration::from_secs(60));
    }
    let _ = std::io::stdin().read(&mut [0]);
    if let Some(mut child) = child {
        // What runs in a terminal ends when that is closed. If one of two shells were killed instead, macOS would keep both
        // for ever.
        if !matches!(words[0], "show" | "ask") {
            child.kill().unwrap();
        }
        child.wait().unwrap();
    }
}

/// Listens on a port behind which there are some more. The checkout for which this is the first one has them, too.
fn listen() -> TcpListener {
    let is_low = |listener: &TcpListener| listener.local_addr().unwrap().port() < 65_000;
    std::iter::repeat_with(|| TcpListener::bind("127.0.0.1:0").unwrap()).find(is_low).unwrap()
}

/// Starts a program in a terminal of its own, as an editor does, and waits until it says something. What is written to its
/// input is typed there.
#[cfg(unix)]
fn show(command: &mut Command) -> std::process::Child {
    use std::os::{fd::FromRawFd, unix::process::CommandExt};
    let (mut outside, mut inside) = (0, 0);
    let unset = std::ptr::null_mut();
    // SAFETY: the numbers of two new files are written there, and nothing else uses them.
    let [mut outside, inside] = unsafe {
        assert_eq!(libc::openpty(&raw mut outside, &raw mut inside, unset, unset.cast(), unset.cast()), 0);
        // If the program had this end as well, the terminal would stay open when we close it.
        assert_eq!(libc::fcntl(outside, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        [outside, inside].map(|end| std::fs::File::from_raw_fd(end))
    };
    let enter = || {
        // SAFETY: this consists of plain system calls, which are allowed between fork and exec.
        assert_eq!(unsafe { libc::login_tty(0) }, 0);
        Ok(())
    };
    // SAFETY: see above; nothing else happens in there.
    let mut child = unsafe { command.stdin(inside).pre_exec(enter).spawn().unwrap() };
    outside.read_exact(&mut [0]).unwrap();
    child.stdin = Some(std::os::fd::OwnedFd::from(outside).into());
    child
}

/// Makes a copy of this program that is called `name`.
fn player(dir: &Path, name: &str) -> PathBuf {
    let program = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::create_dir_all(dir).unwrap();
    copy_program(&std::env::current_exe().unwrap(), &program);
    program
}

/// Waits until a copy of this program has begun. Returns the port on which it listens.
fn port_of(program: &Path) -> u16 {
    let start = Instant::now();
    loop {
        if let Ok(Ok(port)) = std::fs::read_to_string(program.with_extension("ready")).map(|text| text.parse()) {
            return port;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{} does not begin", program.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Leaves a program called `name` running that does what `role` says. Returns its input, and the port on which it
/// listens.
fn leave_playing(lab: &Lab, dir: &Path, name: &str, role: &str) -> (ChildStdin, u16) {
    let program = player(&lab.root().join("bin"), name);
    let input = leave_running(lab, dir, program.to_str().unwrap(), &format!("{PLAY} {role}"));
    (input, port_of(&program))
}

/// Leaves a server running that listens on the first port of the only checkout.
fn leave_server(lab: &Lab, dir: &Path, role: &str) -> ChildStdin {
    let (input, port) = leave_playing(lab, dir, "server", role);
    move_ports(lab, port);
    input
}

/// Gives the only checkout other ports. The first ones are the same in every test, and only one server could have them.
fn move_ports(lab: &Lab, first: u16) {
    let mut slot = lab.slots().remove(0);
    slot["base_port"] = first.into();
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
}

/// A repository with a checkout of the branch x.
fn with_checkout() -> (Lab, PathBuf) {
    let lab = Lab::new(&[(".gitignore", "build/\nnode_modules/\n"), ("ask.sh", "echo Name; read answer\n")]);
    let top = lab.checkout("x");
    (lab, top)
}

/// Tries to give the checkout back, which must fail because of a program.
#[track_caller]
fn expect_refusal(lab: &Lab, program: &str) {
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    let program = program.to_owned() + std::env::consts::EXE_SUFFIX;
    let is_named = said.err.contains("in use by") && said.err.contains(&format!("{program} (pid"));
    assert!(said.code == 1 && is_named, "{}", said.err);
    assert_eq!(lab.list()[0]["state"], "ready");
}

/// Gives the checkout back, which must succeed without ending anything.
#[track_caller]
fn expect_nothing_ended(lab: &Lab) {
    let said = lab.agentree(&["rm", "x"]);
    assert!(said.err.contains("given back") && !said.err.contains("ended"), "{}", said.err);
}

/// What it has started there goes without saying.
#[test]
fn a_program_in_a_checkout_is_listed() {
    let (lab, top) = with_checkout();
    let helper = player(&lab.root().join("bin"), "helper");
    let _server = leave_playing(&lab, &top, "server", &format!("lead {} wait", helper.display()));
    port_of(&helper);
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains(&format!("clean, server{} runs there  ", std::env::consts::EXE_SUFFIX)), "{list}");
}

#[test]
fn a_server_that_was_left_running_is_stopped_only_in_its_checkout() {
    let (lab, top) = with_checkout();
    let mut here = leave_server(&lab, &top, "listen");
    let (mut elsewhere, _) = leave_playing(&lab, &lab.main, "other", "listen");
    if cfg!(windows) {
        // Nobody can ask it to save its data there.
        expect_refusal(&lab, "server");
    } else {
        let said = lab.agentree(&["rm", "x"]);
        assert!(said.err.contains("ended") && said.err.contains("server (pid"), "{}", said.err);
    }
    assert_eq!([&mut here, &mut elsewhere].map(is_running), [cfg!(windows), true]);
}

/// Vite also listens on a port while it builds something, if Node is told to wait for a debugger.
#[test]
fn a_server_on_a_port_of_somebody_else_is_not_stopped() {
    for name in ["server", "vite"] {
        let (lab, top) = with_checkout();
        let (mut server, _) = leave_playing(&lab, &top, name, "listen");
        expect_refusal(&lab, name);
        assert!(is_running(&mut server), "{name} was stopped");
    }
}

/// As with `jest-dev-server`, or with a script that starts a server and looks at its pages.
#[test]
fn a_server_is_not_stopped_while_a_program_runs_that_has_started_it_and_may_need_it() {
    let (lab, top) = with_checkout();
    let server = player(&lab.root().join("bin"), "vite");
    let _tests = leave_playing(&lab, &top, "tests", &format!("lead {} listen", server.display()));
    let port = port_of(&server);
    move_ports(&lab, port);
    expect_refusal(&lab, "tests");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok(), "it was stopped");
}

/// Bun also runs files and nobody has to write their ending, so only the settings of the project tell what it does.
#[test]
#[cfg(unix)]
fn bun_ends_together_with_a_server_that_a_script_of_the_project_starts() {
    let (lab, top) = with_checkout();
    let server = player(&lab.root().join("bin"), "server");
    let line = format!("exec {} {PLAY} listen\n", server.display());
    write(&top, &[("package.json", r#"{"scripts": {"play": "sh server.sh"}}"#), ("web/server.sh", &line)]);
    let _bun = leave_playing(&lab, &top.join("web"), "bun", "wait with sh server.sh");
    move_ports(&lab, port_of(&server));
    let said = lab.agentree(&["rm", "x"]);
    assert!(said.err.contains("bun (pid"), "{}", said.err);
}

/// As with `pytest-flask`. The copy has the same command line as the tests, like a program that starts itself once more.
#[test]
#[cfg(unix)]
fn a_server_in_a_copy_of_a_program_is_not_stopped() {
    let (lab, top) = with_checkout();
    let (_tests, port) = leave_playing(&lab, &top, "tests", "listen apart");
    move_ports(&lab, port);
    expect_refusal(&lab, "tests");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok(), "it was stopped");
}

/// As the daemon of Gradle does when a build is finished.
#[test]
#[cfg(unix)]
fn a_program_that_leaves_the_checkout_need_not_end() {
    let (lab, top) = with_checkout();
    let mut server = leave_server(&lab, &top, "listen and leave");
    expect_nothing_ended(&lab);
    assert!(is_running(&mut server), "it was stopped");
}

#[test]
#[cfg(unix)]
fn whoever_comes_while_a_server_ends_keeps_the_checkout() {
    let (lab, top) = with_checkout();
    let server = leave_server(&lab, &top, "listen on");
    let mut worker = None;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Until it was asked to end.
            std::thread::sleep(Duration::from_millis(500));
            worker = Some(leave_playing(&lab, &top, "worker", "wait"));
            drop(server);
        });
        // Any name will do: for a moment, the worker is still the shell that starts it.
        expect_refusal(&lab, "");
    });
}

#[test]
#[cfg(unix)]
fn a_server_that_does_not_end_is_not_killed_and_all_others_go_on() {
    let (lab, top) = with_checkout();
    let mut server = leave_server(&lab, &top, "listen on");
    let (mut watcher, _) = leave_playing(&lab, &top, "nodemon", "wait");
    expect_refusal(&lab, "server");
    assert_eq!([&mut server, &mut watcher].map(is_running), [true; 2]);
}

/// In the main checkout, something is in the place where git keeps the submodule, so nobody can save the commit.
#[test]
#[cfg(unix)]
fn a_server_goes_on_if_its_checkout_cannot_be_deleted_because_of_a_commit() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "")]);
    let top = lab.checkout("x");
    lab.git_in(&top, &["submodule", "--quiet", "add", library.main.to_str().unwrap(), "more"]);
    lab.git_in(&top.join("more"), &["commit", "-q", "--allow-empty", "-m", "not pushed"]);
    write(&lab.main, &[(".git/modules/more/own", "")]);
    let mut server = leave_server(&lab, &top, "listen");
    let said = lab.agentree_in(&lab.main, &["rm", "--purge", "x"]);
    assert!(said.code == 1 && said.err.contains("git could not use a repository in "), "{}", said.err);
    assert!(is_running(&mut server), "it was stopped");
}

#[test]
#[cfg(unix)]
fn what_only_waits_for_a_server_ends_with_it() {
    let (lab, top) = with_checkout();
    let server = player(&lab.root().join("bin"), "server");
    // At last, Next also starts something that is gone in a moment.
    let mut shell = leave_running(&lab, &top, "sh", &format!("-c '{} {PLAY} listen; sleep 1 &'", server.display()));
    move_ports(&lab, port_of(&server));
    lab.agentree(&["rm", "x"]);
    assert!(!is_running(&mut shell));
}

#[test]
#[cfg(unix)]
fn a_script_that_goes_on_without_its_server_is_not_stopped() {
    let (lab, top) = with_checkout();
    let server = player(&lab.root().join("bin"), "server");
    let line = format!("-c 'exec 4<&0; {} {PLAY} listen <&4 & read answer'", server.display());
    let mut script = leave_running(&lab, &top, "sh", &line);
    move_ports(&lab, port_of(&server));
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    assert!(said.code == 1 && said.err.contains("ended: server (pid"), "{}", said.err);
    assert!(is_running(&mut script), "it was stopped");
}

#[test]
#[cfg(unix)]
fn a_script_is_not_stopped_because_of_a_tool_that_it_runs() {
    let (lab, top) = with_checkout();
    write(&top, &[("node_modules/.bin/tsc", "read answer\n")]);
    let mut script = leave_running(&lab, &top, "sh", "-c 'sh node_modules/.bin/tsc; true'");
    expect_refusal(&lab, "sh");
    assert!(is_running(&mut script), "it was stopped");
}

#[test]
fn a_program_of_the_project_counts_whatever_its_name_is() {
    let (lab, top) = with_checkout();
    let own = player(&top.join("build"), "screen");
    let _input = leave_running(&lab, &top, own.to_str().unwrap(), &format!("{PLAY} wait"));
    port_of(&own);
    expect_refusal(&lab, "screen");
    // Windows does not let anybody delete it while it runs.
    if cfg!(unix) {
        std::fs::remove_file(&own).unwrap();
        expect_refusal(&lab, "screen");
    }
}

#[test]
#[cfg(unix)]
fn a_program_in_a_terminal_of_an_editor_counts() {
    let (lab, top) = with_checkout();
    let _editor = leave_playing(&lab, lab.root(), "code", &format!("show {} 'exec cat ask.sh -'", top.display()));
    expect_refusal(&lab, "cat");
}

#[test]
fn what_an_editor_starts_for_itself_does_not_count() {
    let (lab, top) = with_checkout();
    let program = if cfg!(windows) { "findstr x" } else { "cat" };
    let _editor = leave_playing(&lab, lab.root(), "code", &format!("start {} {program}", top.display()));
    expect_nothing_ended(&lab);
}

#[test]
#[cfg(unix)]
fn a_shell_that_waits_in_a_terminal_does_not_count() {
    // The second one was started by another one, which waits for its end.
    for line in ["exec sh", "sh; true"] {
        let (lab, top) = with_checkout();
        let _window = leave_playing(&lab, lab.root(), "terminal", &format!("show {} '{line}'", top.display()));
        expect_nothing_ended(&lab);
    }
}

/// As with Git Bash, which other programs start by `cmd /c`. The shell in its window is a child of none of them.
#[test]
fn a_window_with_a_shell_does_not_count_and_neither_does_what_waits_for_it() {
    let (lab, top) = with_checkout();
    let [starter, window] = ["git-bash", "mintty"].map(|name| player(&lab.root().join("bin"), name));
    let line = format!("{} {PLAY} lead {} wait", starter.display(), window.display());
    let (shell, order) =
        if cfg!(windows) { ("cmd", format!("/c {line}")) } else { ("sh", format!("-c '{line}; true'")) };
    let _input = leave_running(&lab, &top, shell, &order);
    port_of(&window);
    expect_nothing_ended(&lab);
}

#[test]
#[cfg(unix)]
fn a_script_in_a_terminal_counts() {
    for line in ["exec sh ask.sh", "sh ask.sh; true"] {
        let (lab, top) = with_checkout();
        let _window = leave_playing(&lab, lab.root(), "terminal", &format!("show {} '{line}'", top.display()));
        expect_refusal(&lab, "sh");
    }
}

/// As with an agent, which may use a checkout without standing in it, and which has a shell of its own.
#[test]
#[cfg(unix)]
fn what_has_started_a_program_elsewhere_counts_although_a_shell_waits_there_as_well() {
    let (lab, top) = with_checkout();
    let program = player(&lab.root().join("bin"), "train");
    let line = format!("(cd /; {} {PLAY} show / sh); true", program.display());
    let _input = leave_running(&lab, &top, "sh", &format!("-c '{line}'"));
    port_of(&program);
    expect_refusal(&lab, "sh");
}

/// As with `sudo`. The system does not tell where such a program works.
#[test]
#[cfg(unix)]
fn a_program_of_another_user_in_a_terminal_counts() {
    // SAFETY: a plain system call.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (lab, top) = with_checkout();
    let _window = leave_playing(&lab, lab.root(), "terminal", &format!("ask {} su", top.display()));
    expect_refusal(&lab, "sh");
}

#[test]
fn a_program_that_holds_sessions_is_not_stopped_with_the_checkout_in_which_it_was_started() {
    for name in ["tmux", "ssh"] {
        let (lab, top) = with_checkout();
        // Listens on a port, as an ssh connection does that forwards one.
        let (mut program, _) = leave_playing(&lab, &top, name, "listen");
        expect_nothing_ended(&lab);
        assert!(is_running(&mut program), "{name} was stopped");
    }
}

#[test]
fn a_server_that_a_subagent_has_left_running_is_not_stopped() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = PathBuf::from(lab.hook("WorktreeCreate", &lab.main, &[("name", "agent-1")]).trim_end());
    let mut server = leave_server(&lab, &top, "listen");
    lab.hook("SubagentStart", &top, &[("agent_id", "1")]);
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert!(is_running(&mut server) && top.exists(), "it was stopped");
}

/// Tells agentree that Claude Code does not need a worktree any more.
fn remove_worktree(lab: &Lab, top: &Path) -> common::Said {
    let event = serde_json::json!({ "hook_event_name": "WorktreeRemove", "cwd": lab.main, "worktree_path": top });
    lab.hook_with(&event, &[])
}

#[test]
fn a_hook_does_not_stop_a_server() {
    for name in ["server", "vite"] {
        let (lab, top) = with_checkout();
        let (mut server, port) = leave_playing(&lab, &top, name, "listen");
        move_ports(&lab, port);
        let said = remove_worktree(&lab, &top);
        assert!(said.code == 1 && said.err.contains(&format!("x is in use by {name}")), "{}", said.err);
        assert!(is_running(&mut server) && top.exists(), "{name} was stopped");
    }
}

/// Starts a watcher that runs a program called `worker`, which does what `role` says. Returns the input of the watcher,
/// and the file of the worker.
fn leave_watcher(lab: &Lab, top: &Path, role: &str) -> (ChildStdin, PathBuf) {
    let worker = player(&lab.root().join("bin"), "worker");
    let (watcher, _) = leave_playing(lab, top, "nodemon", &format!("lead {} {role}", worker.display()));
    port_of(&worker);
    (watcher, worker)
}

#[test]
fn a_hook_does_not_stop_what_a_watcher_runs() {
    let (lab, top) = with_checkout();
    let (mut watcher, _) = leave_watcher(&lab, &top, "wait");
    let said = remove_worktree(&lab, &top);
    assert!(said.code == 1 && said.err.contains("nodemon"), "{}{}", said.out, said.err);
    assert!(is_running(&mut watcher) && top.exists(), "it was stopped");
}

/// Lets a session of Claude Code leave a watcher running that runs a server, and remove its worktree after that.
#[cfg(unix)]
fn remove_from_session(lab: &Lab, top: &Path) -> common::Said {
    let [session, watcher, server] =
        ["claude", "watchexec", "server"].map(|name| player(&lab.root().join("bin"), name).display().to_string());
    let event = serde_json::json!({ "hook_event_name": "WorktreeRemove", "cwd": lab.main, "worktree_path": top });
    // Agents run each command in a shell of its own.
    let script = format!(
        "sh -c '{watcher} {PLAY} lead {server} wait alone; true' > ../log 2>&1 &\n\
         until [ -e {server}.ready ]; do sleep 0.1; done\n'{}' hook < ../event\n",
        env!("CARGO_BIN_EXE_agentree")
    );
    write(lab.root(), &[("event", &event.to_string()), ("session.sh", &script)]);
    say(lab.command(session, top).args(PLAY.split(' ')).args(["wait", "with", "sh", "../session.sh", "alone"]))
}

#[test]
#[cfg(unix)]
fn a_session_that_removes_its_worktree_ends_its_own_server() {
    let (lab, top) = with_checkout();
    let said = remove_from_session(&lab, &top);
    assert!(said.out.contains("x: given back") && said.out.contains("server (pid"), "{}{}", said.out, said.err);
}

#[test]
#[cfg(unix)]
fn a_session_that_removes_its_worktree_does_not_stop_the_server_of_somebody_else() {
    let (lab, top) = with_checkout();
    let (mut watcher, _) = leave_watcher(&lab, &top, "wait");
    let said = remove_from_session(&lab, &top);
    assert!(said.err.contains("x is in use by") && said.err.contains("nodemon (pid"), "{}{}", said.out, said.err);
    assert!(is_running(&mut watcher) && top.exists(), "it was stopped");
}

/// A watcher that ends may tell it to end as well, and many programs end at once when they are told for the second time.
#[test]
fn what_a_watcher_runs_can_save_its_data() {
    for role in ["wait and save", "listen and save"] {
        let (lab, top) = with_checkout();
        let (_watcher, worker) = leave_watcher(&lab, &top, role);
        move_ports(&lab, port_of(&worker));
        if cfg!(windows) {
            // Nobody can ask it there.
            expect_refusal(&lab, "worker");
            continue;
        }
        let said = lab.agentree_in(&lab.main, &["rm", "x"]);
        assert!(worker.with_extension("saved").exists(), "{role}: {}", said.err);
        assert!(said.err.contains("given back"), "{role}: {}", said.err);
    }
}

/// Some wait until it has done that, others end before it, and still others kill it.
#[test]
#[cfg(unix)]
fn a_program_that_others_tell_to_end_can_save_its_data() {
    let [wait, leave, kill] = ["kill $!; wait", "kill $!; exit", "kill -KILL $!"];
    let runner = "node_modules/.bin/run-p";
    for (line, order) in [("jobs", wait), ("next", leave), ("nest", kill), ("tsx watch", kill)] {
        let (lab, top) = with_checkout();
        let worker = player(&lab.root().join("bin"), "worker");
        let script = format!("{} {PLAY} listen and save alone &\ntrap '{order}' TERM\nwait\n", worker.display());
        write(&top, &[(&format!("node_modules/.bin/{}", line.split(' ').next().unwrap()), &script)]);
        write(&top, &[(runner, &format!("sh node_modules/.bin/{line}\nexit\n"))]);
        let _input = if line == "jobs" {
            leave_playing(&lab, &top, "nodemon", &format!("start {} sh {runner}", top.display())).0
        } else {
            // These watch the files themselves.
            leave_running(&lab, &top, "sh", runner)
        };
        move_ports(&lab, port_of(&worker));
        let said = lab.agentree_in(&lab.main, &["rm", "x"]);
        assert!(worker.with_extension("saved").exists(), "{line}: {}", said.err);
        assert!(said.err.contains("given back"), "{line}: {}", said.err);
    }
}

/// As with a server that runs its worker with `node --watch`.
#[test]
#[cfg(unix)]
fn what_a_server_runs_by_a_watcher_is_told_only_once_to_end() {
    let (lab, top) = with_checkout();
    let worker = player(&lab.root().join("bin"), "worker");
    let watcher = "node_modules/.bin/nodemon";
    let script = format!("{} {PLAY} wait and save alone &\ntrap 'kill $!; wait' TERM\nwait\n", worker.display());
    write(&top, &[(watcher, &script)]);
    let _server = leave_server(&lab, &top, &format!("listen with sh {watcher}"));
    port_of(&worker);
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    assert!(worker.with_extension("saved").exists() && said.err.contains("given back"), "{}", said.err);
}

/// Some consist of several programs that end only with them, as Wrangler does. Here, that one has to be killed. Others
/// leave behind what they have started, and do not tell it to end.
#[test]
#[cfg(unix)]
fn a_development_server_ends_with_all_that_it_has_started() {
    let verify = |name: &str, role: &str| {
        let (lab, top) = with_checkout();
        let [part, server] = ["part", "server"].map(|name| player(&lab.root().join("bin"), name));
        let role = role.replace("{part}", part.to_str().unwrap()).replace("{server}", server.to_str().unwrap());
        let (mut program, _) = leave_playing(&lab, &top, name, &role);
        move_ports(&lab, port_of(&server));
        lab.agentree(&["rm", "x"]);
        assert!(!is_running(&mut program), "{name}");
    };
    // Each of them takes as long as a program may need to save its data.
    std::thread::scope(|scope| {
        scope.spawn(|| verify("wrangler", "lead {part} lead {server} listen on"));
        scope.spawn(|| verify("vite", "lead {server} listen alone"));
    });
}

/// Agents like to shorten the output.
#[test]
#[cfg(unix)]
fn the_other_programs_of_a_command_line_are_not_in_the_way() {
    let (lab, top) = with_checkout();
    let line = format!("'{}' rm x 2>&1 | tail -n 9", env!("CARGO_BIN_EXE_agentree"));
    let said = say(lab.command("sh", &top).args(["-c", &line]));
    assert!(said.out.contains("given back"), "{}", said.out);
}

#[test]
#[cfg(unix)]
fn a_program_that_the_same_shell_has_started_earlier_is_in_the_way() {
    let (lab, top) = with_checkout();
    let line = format!("sleep 9 & sleep 1.5; '{}' rm x 2>&1; kill $!", env!("CARGO_BIN_EXE_agentree"));
    let said = say(lab.command("sh", &top).args(["-c", &line]));
    assert!(said.out.contains("in use by sleep"), "{}", said.out);
}

#[test]
fn a_hook_waits_for_what_is_gone_in_a_moment() {
    let (lab, top) = with_checkout();
    let (other, _) = leave_playing(&lab, &top, "other", "wait");
    let said = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            drop(other);
        });
        remove_worktree(&lab, &top)
    });
    assert!(said.code == 0 && said.out.contains("given back"), "{}", said.err);
}

#[test]
fn a_hook_names_the_helpers_that_it_has_stopped() {
    let (lab, top) = with_checkout();
    let (mut helper, _) = leave_playing(&lab, &top, "gopls", "wait");
    let said = remove_worktree(&lab, &top);
    assert!(said.out.contains("ended") && said.out.contains("gopls"), "{}{}", said.out, said.err);
    assert!(!is_running(&mut helper));
}

#[test]
fn what_runs_in_the_checkout_of_an_earlier_commit_is_named() {
    let lab = Lab::new(&[("a.txt", "")]);
    let move_on = || {
        lab.git(&["commit", "-q", "--allow-empty", "-m", "next"]);
        lab.git(&["tag", "--force", "v1"]);
        lab.agentree(&["new", "--detach", "v1"])
    };
    let first = move_on();
    let _helper = leave_playing(&lab, Path::new(first.out.trim_end()), "gopls", "wait");
    let second = move_on();
    assert!(second.err.contains("ended with the earlier checkout of v1: gopls"), "{}", second.err);
    let (mut worker, _) = leave_playing(&lab, Path::new(second.out.trim_end()), "worker", "wait");
    let third = move_on();
    assert!(third.err.contains(": v1 is in use by worker"), "{}", third.err);
    assert!(is_running(&mut worker), "it was stopped");
}

#[test]
fn a_foreign_worktree_does_not_change_while_somebody_works_there() {
    let lab = Lab::new(&[(".gitignore", ".env\n"), ("a.txt", "")]);
    write(&lab.main, &[(".env", "PORT=3000\n")]);
    let top = lab.root().join("own");
    lab.git(&["worktree", "add", "-q", "-b", "x", top.to_str().unwrap()]);
    lab.agentree_in(&top, &["adopt"]);
    let settings = read(top.join(".env"));
    let (mut worker, _) = leave_playing(&lab, &top, "worker", "wait");
    for args in [&["rm", "x"][..], &["rm", "--force", "x"]] {
        let said = lab.agentree_in(&lab.main, args);
        assert!(said.code == 1 && said.err.contains("agentree rm --purge --force x"), "{}", said.err);
    }
    assert_eq!(read(top.join(".env")), settings);
    lab.agentree(&["rm", "--purge", "--force", "x"]);
    assert_eq!(read(top.join(".env")), "PORT=3000\n");
    assert!(is_running(&mut worker), "it was stopped");
}

#[test]
#[cfg(unix)]
fn a_checkout_in_which_somebody_works_is_deleted_only_by_force() {
    let (lab, top) = with_checkout();
    let (mut worker, _) = leave_playing(&lab, &top, "worker", "wait");
    let said = lab.agentree_in(&lab.main, &["rm", "--purge", "x"]);
    assert!(said.code == 1 && said.err.contains("agentree rm --purge --force x") && top.exists(), "{}", said.err);
    let said = lab.agentree(&["rm", "--purge", "--force", "x"]);
    assert!(said.err.contains("still running") && said.err.contains("worker (pid"), "{}", said.err);
    assert!(is_running(&mut worker) && !top.exists());
}

const AGENT: &str = "TEST_IS_AGENT";

/// A coding agent for the next tests. It works in a checkout from elsewhere, and a helper of its own stands there. It
/// gives the checkout back when it can read something.
#[test]
#[ignore = "another test starts it"]
fn gemini() {
    let Some(agentree) = std::env::var_os(AGENT) else { return };
    let run = |args: &[&str]| say(Command::new(&agentree).args(args));
    let top = run(&["new", "x"]).out;
    let mut helper = Command::new(if cfg!(windows) { "findstr" } else { "cat" });
    helper.args(cfg!(windows).then_some("x")).current_dir(top.trim_end()).stdin(Stdio::piped());
    let mut helper = helper.spawn().unwrap();
    println!("\nready");
    std::io::stdin().read_line(&mut String::new()).unwrap();
    println!("\n{}", run(&["rm", "x"]).err);
    helper.kill().unwrap();
    helper.wait().unwrap();
}

/// Starts the agent above with a program that has the given name, as if it was a script for it.
fn start_agent(lab: &Lab, name: &str) -> (std::process::Child, BufReader<std::process::ChildStdout>) {
    let program = lab.root().join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    copy_program(&std::env::current_exe().unwrap(), &program);
    let mut command = lab.command(&program, &lab.main);
    command.args(["gemini", "--exact", "--ignored", "--nocapture"]).env(AGENT, env!("CARGO_BIN_EXE_agentree"));
    let mut agent = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut output = BufReader::new(agent.stdout.take().unwrap());
    let mut line = String::new();
    while line != "ready\n" {
        line.clear();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "the agent has ended");
    }
    (agent, output)
}

#[test]
fn an_agent_that_is_a_script_keeps_the_checkout_that_it_works_in() {
    let lab = Lab::new(&[("a.txt", "")]);
    let (mut agent, _output) = start_agent(&lab, "node");
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    drop(agent.stdin.take());
    agent.wait().unwrap();
    assert!(said.code == 1 && said.err.contains("gemini (pid"), "{}", said.err);
}

#[test]
fn an_agent_can_give_a_checkout_back_although_its_helpers_stand_there() {
    let lab = Lab::new(&[("a.txt", "")]);
    let (mut agent, mut output) = start_agent(&lab, "claude");
    drop(agent.stdin.take());
    let mut said = String::new();
    output.read_to_string(&mut said).unwrap();
    agent.wait().unwrap();
    assert!(said.contains("x: given back"), "{said}");
}

#[test]
fn a_process_of_agentree_does_not_count_as_somebody_at_work() {
    let lab = Lab::new(&[("a.txt", "")]);
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.checkout("x"));
    let mut waiting = command.arg("hook").stdin(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    drop(waiting.stdin.take());
    waiting.wait().unwrap();
    assert_eq!(said.code, 0, "{}", said.err);
}

#[test]
fn a_program_that_nobody_knows_is_not_stopped() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    let mut input =
        leave_running(&lab, &top, if cfg!(windows) { "findstr" } else { "cat" }, if cfg!(windows) { "x" } else { "" });
    let said = lab.agentree_in(&lab.main, &["rm", "x"]);
    assert!(said.code == 1 && said.err.contains("x is in use by"), "{}", said.err);
    let said = lab.agentree(&["rm", "--force", "x"]);
    assert!(said.err.contains("kept") && top.exists(), "{}", said.err);
    assert!(std::io::Write::write_all(&mut input, b"\n").is_ok(), "it was stopped");
}

/// Everything in the main checkout that an agent could reach by mistake is made unreadable for a checkout.
#[test]
#[cfg(target_os = "macos")]
fn a_checkout_works_without_access_to_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "node_modules\n"), ("a.sh", "cat node_modules/x/index.js\n")]);
    write(&lab.main, &[("node_modules/x/index.js", "from here\n")]);
    let top = lab.checkout("x");
    let profile = format!(
        "(version 1)(allow default)(deny file-read* file-write* (subpath \"{main}\"))\
         (allow file-read-metadata (literal \"{main}\"))(allow file-read* (subpath \"{main}/.git\"))",
        main = lab.main.display()
    );
    let run = |dir: &Path, script: &str| {
        common::say(lab.command("sandbox-exec", dir).args(["-p", &profile, "sh", "-c", script]))
    };
    let there = run(lab.root(), &format!("cat '{}/a.sh'", lab.main.display()));
    assert_ne!(there.code, 0, "the test proves nothing");
    let here = run(&top, "sh a.sh && git status --porcelain");
    assert_eq!((here.code, &*here.out), (0, "from here\n"), "{}", here.err);
}

/// Runs agentree where it cannot see other programs. `None` if this system has no such sandbox.
#[cfg(target_os = "macos")]
fn in_sandbox(lab: &Lab, args: &[&str]) -> Option<common::Said> {
    let profile = "(version 1)(allow default)(deny process-info* (target others))";
    let mut command = lab.command("sandbox-exec", &lab.main);
    Some(common::say(command.args(["-p", profile, env!("CARGO_BIN_EXE_agentree")]).args(args)))
}

#[cfg(target_os = "linux")]
fn in_sandbox(lab: &Lab, args: &[&str]) -> Option<common::Said> {
    use std::os::unix::process::CommandExt;
    // The rules of Landlock are about files, but none of its programs can look at those outside.
    let only_sockets: u64 = 1 << 9;
    // SAFETY: the kernel reads one number from the address.
    let rules = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &raw const only_sockets, 8, 0) };
    if rules < 0 {
        return None;
    }
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let enter = move || {
        // SAFETY: plain system calls, which are allowed between fork and exec.
        let failed = unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(libc::SYS_landlock_restrict_self, rules, 0) != 0
        };
        if failed { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    };
    // SAFETY: the function above does nothing that is forbidden after a fork.
    Some(common::say(unsafe { command.args(args).pre_exec(enter) }))
}

/// Otherwise it would take away a checkout in which somebody works.
#[test]
#[cfg(unix)]
fn a_sandbox_that_hides_other_programs_is_noticed() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    let Some(said) = in_sandbox(&lab, &["rm", "x"]) else { return };
    assert!(said.code == 1 && said.err.contains("because this is a sandbox"), "{}", said.err);
    let said = in_sandbox(&lab, &["rm", "x", "--force"]).unwrap();
    assert!(said.err.contains("kept") && top.exists(), "{}", said.err);
}

#[test]
#[cfg(unix)]
fn a_checkout_can_be_deleted_from_a_sandbox_by_force() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    let Some(said) = in_sandbox(&lab, &["rm", "--purge", "x"]) else { return };
    assert!(said.err.contains("agentree rm --purge --force") && top.exists(), "{}", said.err);
    let said = in_sandbox(&lab, &["rm", "--purge", "--force", "x"]).unwrap();
    lab.settle();
    assert!(said.code == 0 && !top.exists(), "{}", said.err);
}

/// Runs a line of text in the shell of a container, where the numbers of processes begin anew. The program is in the
/// variable `AGENTREE`. `None` if the system does not allow that.
#[cfg(target_os = "linux")]
fn in_container(lab: &Lab, line: &str) -> Option<common::Said> {
    let mut command = lab.command("unshare", &lab.main);
    command.args(["--user", "--map-root-user", "--uts", "--pid", "--fork", "--mount-proc", "sh", "-c"]);
    let said = say(command.arg(format!("hostname inside; {line}")).env("AGENTREE", env!("CARGO_BIN_EXE_agentree")));
    (!said.err.starts_with("unshare: ")).then_some(said)
}

/// All programs of a desktop are below a process of the user that may do a little more than they.
#[test]
#[cfg(target_os = "linux")]
fn a_process_with_more_rights_is_no_sign_of_a_sandbox() {
    let lab = Lab::new(&[("a.txt", "")]);
    // The shells stay above agentree, because they have something left to do.
    let rm = "setpriv --inh-caps=-all --bounding-set=-all $AGENTREE rm x";
    let line = format!("sh -c '$AGENTREE new x && {rm}; exit $?'; exit $?");
    let Some(said) = in_container(&lab, &line) else { return };
    assert_eq!(said.code, 0, "{}", said.err);
}

#[test]
#[cfg(target_os = "linux")]
fn a_checkout_that_is_used_outside_of_a_container_is_not_taken_back_inside() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = lab.checkout("x");
    let Some(said) = in_container(&lab, "$AGENTREE rm x") else { return };
    assert!(said.code == 1 && said.err.contains("another container") && top.exists(), "{}", said.err);
    lab.agentree(&["rm", "x"]);
}

/// Everything below some directories apart from what git keeps: names, contents, and times of files.
struct State(BTreeSet<(PathBuf, String, SystemTime)>);

impl State {
    fn of(dirs: &[&Path]) -> Self {
        Self(dirs.iter().flat_map(|dir| state_of(dir)).collect())
    }

    /// Checks that nothing has changed.
    fn check(&self, dirs: &[&Path], when: &str) {
        let now = Self::of(dirs);
        let changes: Vec<_> = self.0.symmetric_difference(&now.0).collect();
        assert!(changes.is_empty(), "{when}: {changes:#?}");
    }
}

fn state_of(dir: &Path) -> Vec<(PathBuf, String, SystemTime)> {
    let mut found = Vec::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten().filter(|entry| entry.file_name() != ".git") {
            let meta = entry.path().symlink_metadata().unwrap();
            if meta.is_dir() {
                open.push(entry.path());
            }
            if meta.is_file() {
                found.push((entry.path(), read(entry.path()), meta.modified().unwrap()));
            } else {
                found.push((entry.path(), String::new(), SystemTime::UNIX_EPOCH));
            }
        }
    }
    found
}

#[test]
fn a_link_of_the_branch_does_not_lead_us_out_of_the_checkout() {
    let lab = Lab::new(&[(".gitignore", "cache/\n.env\ndist/\n"), ("shared/readme", "")]);
    let outside = lab.root().join("outside");
    write(&outside, &[("cache/precious", "mine"), ("dist/precious", "mine"), (".env", "KEY=outside\n")]);
    std::fs::create_dir(outside.join("empty")).unwrap();
    lab.git(&["switch", "-q", "-c", "linked"]);
    lab.git(&["rm", "-q", "-r", "shared"]);
    link(&outside, &lab.main.join("shared"));
    lab.commit("a link");
    ["again", "third"].iter().for_each(|branch| drop(lab.git(&["branch", branch])));
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("shared/cache/new", "from main"), ("shared/dist/new", "from main")]);
    write(&lab.main, &[("shared/.env", "PORT=3000\nKEY=main\n")]);
    let before = State::of(&[&outside]);

    lab.checkout("linked");
    before.check(&[&outside], "new");
    lab.checkout("other");
    lab.agentree(&["rm", "other"]);
    lab.settle();
    lab.checkout("again");
    before.check(&[&outside], "taken over");
    let foreign = lab.root().join("foreign");
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap(), "third"]);
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    before.check(&[&outside], "adopted");
}

/// What build tools keep, with everything that agentree treats in a special way.
fn write_builds(dir: &Path) {
    write(dir, &[(".next/BUILD_ID", "1"), (".next/cache/x", "http://localhost:3000"), (".next/dev/cache/x", "1")]);
    write(dir, &[(".vercel/project.json", "{}"), (".vercel/output/page.js", "http://localhost:3000")]);
    write(dir, &[(".turbo/cache/1", "http://localhost:3000"), (".nx/cache/1", "1"), (".nx/workspace-data/d/x", "1")]);
    write(
        dir,
        &[("target/.rustc_info.json", "{}"), ("target/debug/.fingerprint/shop-0123456789abcdef/invoked.timestamp", "")],
    );
    write(dir, &[("dist/app.js", "http://localhost:3000"), ("uploads/picture", "1"), ("node_modules/x/index.js", "1")]);
}

const BUILDS: [&str; 8] = [".next", ".vercel", ".turbo", ".nx", "target", "dist", "uploads", "node_modules"];

fn with_builds() -> Lab {
    let ignored = BUILDS.join("\n") + "\n.env\n";
    let files =
        [(".gitignore", &*ignored), ("turbo.json", "{}"), ("nx.json", "{}"), ("package.json", "{}"), ("a.rs", "")];
    let lab = Lab::new(&files);
    lab.git(&["branch", "old"]);
    write(&lab.main, &[("a.rs", "new"), ("a.js", "new")]);
    lab.commit("second");
    write(&lab.main, &[(".env", "PORT=3000\nURL=http://localhost:3000\n")]);
    lab
}

#[test]
fn links_of_the_main_checkout_do_not_lead_us_out_of_the_checkout() {
    let lab = with_builds();
    let outside = lab.root().join("outside");
    write_builds(&outside);
    BUILDS.iter().for_each(|name| link(&outside.join(name), &lab.main.join(name)));
    let others = [&*outside, &*lab.main];
    let before = State::of(&others);
    lab.checkout("old");
    before.check(&others, "new");
    lab.agentree(&["rm", "old"]);
    lab.settle();
    lab.checkout("new");
    before.check(&others, "taken over");
    lab.agentree(&["rm", "new"]);
    lab.settle();
    before.check(&others, "given back");
}

/// For example to a faster disk. The next branch would write to the same place.
#[test]
fn links_of_the_last_user_are_not_for_the_next_branch() {
    let lab = with_builds();
    write(&lab.main, &[(".next/BUILD_ID", "1"), (".next/cache/x", "")]);
    let (disk, top) = (lab.root().join("disk"), lab.checkout("x"));
    write_builds(&disk);
    delete(&top.join(".next/cache"));
    let places = [".next/cache", "target", "dist", "node_modules"];
    places.iter().for_each(|place| link(&disk.join(place), &top.join(place)));
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let next = lab.checkout("y");
    let left: Vec<_> = places.iter().filter(|place| next.join(place).is_symlink()).collect();
    assert_eq!((lab.slots().len(), left), (1, vec![]));
}

#[test]
fn a_worktree_that_is_linked_to_the_main_checkout_gets_copies() {
    let lab = with_builds();
    write_builds(&lab.main);
    let foreign = lab.root().join("foreign");
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap(), "old"]);
    BUILDS.iter().for_each(|name| link(&lab.main.join(name), &foreign.join(name)));
    let before = State::of(&[&lab.main]);
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    before.check(&[&lab.main], "adopted");
}

/// Such as Claude Code makes them.
#[test]
fn a_worktree_in_the_main_checkout_keeps_a_link_of_its_own() {
    let lab = Lab::new(&[(".gitignore", "data*\n.claude/\n"), ("a.txt", "")]);
    write(&lab.main, &[("data/a", "main")]);
    let foreign = lab.main.join(".claude/worktrees/x");
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap()]);
    write(&foreign, &[("data-mine/a", "mine")]);
    link(&foreign.join("data-mine"), &foreign.join("data"));
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    assert_eq!(read(foreign.join("data/a")), "mine");
}

#[test]
fn a_cache_is_not_copied_through_a_link_of_an_adopted_worktree() {
    let lab = Lab::new(&[(".gitignore", ".next\n"), ("a.js", "")]);
    write(&lab.main, &[(".next/BUILD_ID", ""), (".next/cache/a", "")]);
    let (disk, foreign) = (lab.root().join("disk"), lab.root().join("foreign"));
    std::fs::create_dir(&disk).unwrap();
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap()]);
    // So the main checkout has the wrong build, and only the cache in it is of use.
    write(&foreign, &[("a.js", "changed")]);
    link(&disk, &foreign.join(".next"));
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    assert!(names_in(&disk).is_empty());
}

#[test]
fn files_behind_links_keep_their_times_when_a_worktree_is_adopted() {
    let lab = Lab::new(&[(".gitignore", "data\ntarget\n"), ("docs/a.md", "")]);
    // Cargo compares the times of the sources with that of what it has built.
    write(&lab.main, &[("target/.rustc_info.json", "{}")]);
    let outside = lab.root().join("outside");
    write(&outside, &[("docs/a.md", ""), ("data/a.csv", "")]);
    let foreign = lab.root().join("foreign");
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap()]);
    std::fs::remove_dir_all(foreign.join("docs")).unwrap();
    ["docs", "data"].iter().for_each(|name| link(&outside.join(name), &foreign.join(name)));
    let before = State::of(&[&outside]);
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    assert!(foreign.join("target/.rustc_info.json").exists());
    before.check(&[&outside], "adopted");
}

#[test]
fn a_submodule_that_is_a_link_to_another_clone_is_left_alone() {
    let library = Lab::new(&[("lib.txt", "1\n")]);
    let lab = Lab::new(&[("a.txt", "")]);
    let url = library.main.to_str().unwrap();
    lab.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", url, "lib"]);
    lab.commit("submodule");
    let clone = lab.root().join("library");
    lab.git(&["clone", "-q", url, clone.to_str().unwrap()]);
    write(&clone, &[("lib.txt", "2\n")]);
    lab.commit_in(&clone, "not pushed");
    std::fs::remove_dir_all(lab.main.join("lib")).unwrap();
    link(&clone, &lab.main.join("lib"));
    let said = lab.agentree_in(&lab.main, &["new", "x"]);
    assert!(clone.join(".git").join("HEAD").exists(), "{:?}", names_in(&clone));
    assert_eq!(said.code, 0, "{}", said.err);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    assert_eq!(lab.git_in(&clone, &["log", "-1", "--format=%s"]), "not pushed");
    assert_eq!(lab.git_in(&clone, &["status", "--porcelain"]), "");
}

/// Work in a clone of a library that nobody else has. Links in the place of submodules lead there.
#[test]
fn a_link_in_the_place_of_a_submodule_does_not_lead_us_out_of_the_checkout() {
    let (library, lab) = Lab::with_submodule(&[(".gitignore", "dist\n"), ("lib.txt", "1\n")]);
    let (url, outside) = (library.main.to_str().unwrap(), lab.root().join("outside"));
    lab.git(&["submodule", "add", "-q", url, "libs/lib"]);
    lab.commit("another submodule");
    lab.git(&["clone", "-q", url, outside.join("lib").to_str().unwrap()]);
    write(&outside, &[("lib/lib.txt", "edited\n"), ("lib/new.txt", "new\n"), ("lib/dist/a", "built\n")]);
    lab.git(&["switch", "-q", "-c", "linked"]);
    lab.git(&["rm", "-q", "-r", "lib", "libs/lib"]);
    let _ = std::fs::remove_dir(lab.main.join("libs"));
    link(&outside.join("lib"), &lab.main.join("lib"));
    link(&outside, &lab.main.join("libs"));
    lab.commit("links");
    ["again", "third"].iter().for_each(|branch| drop(lab.git(&["branch", branch])));
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["submodule", "--quiet", "update"]);
    write(&lab.main, &[("lib/dist/a", "of main\n"), ("libs/lib/dist/a", "of main\n")]);
    let before = State::of(&[&outside]);

    lab.checkout("linked");
    before.check(&[&outside], "new");
    lab.checkout("other");
    lab.agentree(&["rm", "other"]);
    lab.settle();
    lab.checkout("again");
    before.check(&[&outside], "taken over");
    let foreign = lab.root().join("foreign");
    lab.git(&["worktree", "add", "-q", foreign.to_str().unwrap(), "third"]);
    assert_eq!(lab.agentree_in(&foreign, &["adopt"]).code, 0);
    before.check(&[&outside], "adopted");
    let changes = lab.git_in(&outside.join("lib"), &["status", "--porcelain"]);
    assert_eq!(changes, " M lib.txt\n?? new.txt", "git finds other changes than before");
}

/// Git writes down in a file of its own where such a submodule has its files.
#[test]
fn a_submodule_with_a_part_of_its_files_does_not_lead_us_into_the_main_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("src/a.txt", "1\n"), ("docs/b.txt", "1\n")]);
    lab.git_in(&lab.main.join("lib"), &["sparse-checkout", "set", "--cone", "src"]);
    write(&lab.main, &[("lib/src/a.txt", "edited\n"), ("lib/src/new.txt", "")]);
    let before = State::of(&[&lab.main]);
    let top = lab.checkout("x");
    before.check(&[&lab.main], "new");
    assert_eq!((read(top.join("lib/src/a.txt")), names_in(&top.join("lib/src"))), ("1\n".into(), vec!["a.txt".into()]));
    lab.agentree(&["rm", "x"]);
    lab.settle();
    before.check(&[&lab.main], "given back");
}
