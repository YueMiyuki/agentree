//! The life of checkouts, from the outside.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, database, link, names_in, read, rename, say, write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

fn shop() -> Lab {
    Lab::new(&[(".gitignore", ".env\ndist/\n*.local\n"), ("src/main.js", "one\n"), ("README.md", "shop\n")])
}

#[test]
fn a_new_branch_starts_at_the_commit_of_the_main_checkout() {
    let lab = shop();
    let top = lab.checkout("feat/login");
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "feat/login");
    assert_eq!(lab.git_in(&top, &["rev-parse", "HEAD"]), lab.git(&["rev-parse", "main"]));
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    lab.verify();
}

#[test]
fn asking_again_gives_the_same_checkout() {
    let lab = shop();
    assert_eq!(lab.checkout("a"), lab.checkout("a"));
    assert_eq!(lab.list().len(), 1);
}

#[test]
fn a_branch_of_a_colleague_that_was_fetched_too_late_is_named() {
    let lab = shop();
    let tops = ["review", "own"].map(|branch| lab.checkout(branch));
    write(&tops[1], &[("own.txt", "")]);
    lab.commit_in(&tops[1], "own work");
    lab.git(&["switch", "-q", "-c", "theirs"]);
    write(&lab.main, &[("theirs.txt", "")]);
    lab.commit("the work of a colleague");
    for branch in ["review", "own"] {
        lab.git(&["update-ref", &format!("refs/remotes/origin/{branch}"), "theirs"]);
    }
    lab.git(&["switch", "-q", "main"]);
    let is_told = |dir: &Path, args: &[&str]| {
        let said = lab.agentree_in(dir, args).err;
        said.contains("origin/review has commits") && said.contains("run there: git merge origin/review")
    };
    let run = ["run", "review", "--", "git", "--version"];
    assert!(is_told(&lab.main, &["new", "review"]) && is_told(&lab.main, &run) && is_told(&tops[0], &["adopt"]));
    lab.git(&["pack-refs", "--all"]);
    assert!(is_told(&lab.main, &["new", "review"]));
    // Whoever has gone on knows what the branch is about.
    assert!(!lab.agentree(&["new", "own"]).err.contains("origin/"));
    lab.git_in(&tops[0], &["merge", "-q", "origin/review"]);
    assert!(!is_told(&lab.main, &["new", "review"]));
}

/// The checkout of the commit that a name stands for.
fn detached(lab: &Lab, name: &str) -> PathBuf {
    PathBuf::from(lab.agentree(&["new", "--detach", name]).out.trim_end())
}

#[test]
fn a_branch_and_its_commit_have_checkouts_of_their_own() {
    let lab = shop();
    lab.git(&["branch", "b"]);
    let (a, commit_of_b) = (lab.checkout("a"), detached(&lab, "b"));
    let (commit_of_a, b) = (detached(&lab, "a"), lab.checkout("b"));
    let branches = [&a, &b, &commit_of_a, &commit_of_b].map(|top| lab.git_in(top, &["branch", "--show-current"]));
    assert_eq!(branches, ["a", "b", "", ""]);
    let again = [lab.checkout("a"), lab.checkout("b"), detached(&lab, "a"), detached(&lab, "b")];
    assert_eq!(again, [a, b, commit_of_a, commit_of_b]);
}

#[test]
fn a_commit_is_checked_out_again_if_somebody_has_gone_on_from_it() {
    let lab = shop();
    let first = detached(&lab, "main");
    write(&first, &[("new.txt", "")]);
    lab.commit_in(&first, "more");
    let said = lab.agentree(&["new", "--detach", "main"]);
    let second = PathBuf::from(said.out.trim_end());
    assert!(first.join("new.txt").exists() && !second.join("new.txt").exists());
    assert!(said.err.contains("to go on there: agentree new shop-1"), "{}", said.err);
    assert_eq!(lab.checkout("shop-1"), first);
}

#[test]
fn a_branch_that_was_begun_in_the_checkout_of_a_commit_is_found_there() {
    let lab = shop();
    let top = detached(&lab, "main");
    lab.git_in(&top, &["switch", "-q", "-c", "b"]);
    write(&top, &[("new.txt", "")]);
    assert_eq!(lab.checkout("b"), top);
    lab.agentree(&["rm", "b"]);
    assert_eq!(lab.checkout("b"), top, "after it was given back with work in it");
}

#[test]
fn of_the_ignored_files_only_those_that_the_team_has_listed_are_copied() {
    let list = (".worktreeinclude", ".env.local\nuploads/logo.png\nuploads/a.db\nuploads/raw/\n");
    let config = ("agentree.toml", "[files]\nskip = [\"uploads/raw\"]\n");
    let rules = (".gitignore", "*.local\nuploads/\nnode_modules/*\n.cache/*\n!.gitkeep\n");
    let lab = Lab::new(&[rules, ("node_modules/.gitkeep", ""), (".cache/.gitkeep", ""), list, config]);
    write(&lab.main, &[(".env.local", ""), ("uploads/logo.png", ""), ("uploads/private.png", "")]);
    for name in ["a", "b"].map(|name| format!("uploads/{name}.db")) {
        write(&lab.main, &[(&name, &database("")), (&format!("{name}-wal"), "")]);
    }
    // Packages and caches are copied in any case.
    write(&lab.main, &[("uploads/raw/logo.png", ""), ("node_modules/a/index.js", ""), (".cache/a", "")]);
    // So many that no command line has room for their names.
    let (depth, count) = if cfg!(windows) { (0, 300) } else { (6, 2_700) };
    let long = "x".repeat(120);
    let dir = lab.main.join(format!("{long}/").repeat(depth));
    write(&dir, &[("tracked", "")]);
    lab.commit("a deep directory");
    for number in 0..count {
        std::fs::write(dir.join(format!("{number}-{long}.local")), "").unwrap();
    }
    let top = lab.checkout("x");
    let ignored = lab.git_in(&top, &["ls-files", "--others", "--ignored", "--exclude-standard"]);
    // Without its log, a database would lack the last changes.
    let databases = ["uploads/a.db", "uploads/a.db-wal"];
    let others = [".cache/a", ".env.local", "node_modules/a/index.js"];
    assert_eq!(ignored.lines().collect::<Vec<_>>(), [&others[..], &databases, &["uploads/logo.png"]].concat());
}

#[test]
fn of_what_git_would_show_as_new_not_even_directories_get_into_a_checkout() {
    let lab = shop();
    lab.git(&["branch", "old"]);
    write(&lab.main, &[(".gitignore", ".env\ndist/\n*.local\nexports/\nphotos/\n")]);
    lab.commit("the old branch does not ignore these directories");
    write(&lab.main, &[("exports/a/1.csv", ""), ("photos/1.jpg", ""), ("photos/of.local", "")]);
    write(&lab.main, &[("notes/a/new.txt", ""), ("drafts/new.txt", ""), ("drafts/of.local", "")]);
    let top = lab.checkout("old");
    assert_eq!(names_in(&top), [".git", ".gitignore", "README.md", "drafts", "photos", "src"]);
    assert_eq!([names_in(&top.join("drafts")), names_in(&top.join("photos"))], [["of.local"], ["of.local"]]);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

#[test]
fn ignored_files_are_copied_but_neither_edits_nor_new_files() {
    let lab = shop();
    write(&lab.main, &[(".env", "SECRET=1\n"), ("src/main.js", "edited\n"), ("new.txt", "")]);
    let top = lab.checkout("a");
    assert_eq!(read(top.join(".env")), "SECRET=1\n");
    assert_eq!(read(top.join("src/main.js")), "one\n");
    assert!(!top.join("new.txt").exists());
    assert_eq!(read(lab.main.join("src/main.js")), "edited\n");
}

#[test]
fn a_released_checkout_is_taken_over_at_once_under_a_new_path() {
    let lab = shop();
    let first = lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    let second = lab.checkout("b");
    assert_ne!(first, second);
    assert!(!first.exists());
    assert_eq!(lab.slots().len(), 1, "{:#?}", lab.slots());
    lab.verify();
}

/// It has the lock for a moment longer than it needs to prepare a checkout.
#[test]
fn a_released_checkout_is_taken_over_even_if_the_background_process_is_not_quite_done_with_it() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let lock = std::fs::File::open(lab.main.join(".git/agentree/slots/shop-2.lock")).unwrap();
    lock.lock().unwrap();
    let second = std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = lock.unlock();
        });
        lab.checkout("b")
    });
    assert_eq!(second, lab.root().join("shop-2"));
}

#[test]
fn a_released_checkout_stays_if_nobody_can_write_down_who_has_its_ports() {
    let lab = shop();
    lab.checkout("a");
    let ports = lab.list()[0]["ports"].clone();
    // As in a sandbox where only the project can be changed: what should be a file cannot be opened.
    let closed = lab.root().join("closed");
    std::fs::create_dir_all(closed.join("lock")).unwrap();
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    assert_eq!(say(command.args(["rm", "a"]).env("AGENTREE_HOME", closed)).code, 0);
    let start = std::time::Instant::now();
    // The background process writes down why it has failed.
    while lab.slots().iter().all(|slot| slot["problems"] == serde_json::json!([])) {
        assert!(start.elapsed().as_secs() < 20, "{:#?}", lab.slots());
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    lab.checkout("b");
    lab.settle();
    let found = lab.list();
    assert_eq!((found.len(), &found[0]["name"], &found[0]["ports"]), (1, &"b".into(), &ports));
}

/// As in the top directory of the system drive of Windows, where everybody may make directories, but only administrators
/// files.
#[cfg(target_os = "macos")]
#[test]
fn a_checkout_can_be_made_where_nobody_may_make_files() {
    let lab = shop();
    let change_rule = |action| {
        let mut chmod = std::process::Command::new("/bin/chmod");
        assert!(chmod.args([action, "everyone deny add_file"]).arg(lab.root()).status().unwrap().success());
    };
    change_rule("+a");
    let made = lab.agentree_in(&lab.main, &["new", "a"]);
    change_rule("-a");
    assert_eq!(made.code, 0, "{}", made.err);
}

#[cfg(windows)]
#[test]
fn nobody_waits_for_a_checkout_that_cannot_be_renamed_because_a_terminal_stands_in_it() {
    let lab = shop();
    let mut terminal = std::process::Command::new("cmd");
    let terminal = terminal.current_dir(lab.checkout("a")).stdin(std::process::Stdio::piped()).spawn();
    lab.agentree(&["rm", "a"]);
    let said =
        say(lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main).args(["new", "b"]).env("AGENTREE_TRACE", "1"));
    // It ends together with its input.
    terminal.unwrap().wait().unwrap();
    assert!(said.code == 0 && !said.err.contains("rename"), "{}", said.err);
}

#[test]
fn checkouts_can_be_moved_to_a_directory_in_the_main_checkout() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    write(&lab.main, &[("agentree.toml", "dir = '.claude/worktrees'\n")]);
    lab.commit("dir");
    let place = lab.main.join(".claude/worktrees");
    for top in ["b", "c"].map(|branch| lab.checkout(branch)) {
        assert!(top.parent() == Some(&place) && !top.join(".claude/worktrees").exists(), "{}", top.display());
    }
    assert_eq!(lab.git(&["status", "--porcelain"]), "");
}

/// Whoever has them does not stand in the checkout, so nothing else is wrong with it.
#[test]
fn a_used_checkout_whose_ports_somebody_else_has_gets_others() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let first_port = || u16::try_from(lab.slots()[0]["base_port"].as_u64().unwrap()).unwrap();
    let port = first_port();
    // Another test may be looking whether it is free.
    let _server = std::iter::repeat_with(|| std::net::TcpListener::bind(("127.0.0.1", port))).find_map(Result::ok);
    lab.checkout("b");
    assert_eq!(lab.slots().len(), 1);
    assert_ne!(first_port(), port);
}

/// Such as the background process, when it has deleted what is left of the last branch.
#[test]
fn a_free_checkout_is_used_although_somebody_has_just_changed_its_record() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let mut slot = lab.slots().remove(0);
    let record = format!(".git/agentree/slots/{}.json", slot["id"].as_str().unwrap());
    let lock = std::fs::File::open(lab.main.join(&record).with_extension("lock")).unwrap();
    lock.lock().unwrap();
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let mut child = command.args(["new", "b"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    // It has made its list, and waits for the lock.
    std::thread::sleep(Duration::from_secs(1));
    slot["used"] = (slot["used"].as_u64().unwrap() - 1).into();
    write(&lab.main, &[(&record, &slot.to_string())]);
    lock.unlock().unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(lab.slots().len(), 1);
}

#[test]
fn a_taken_over_checkout_shows_nothing_of_the_branch_before() {
    let lab = shop();
    write(&lab.main, &[(".env", "A=1\n")]);
    let first = lab.checkout("a");
    write(&first, &[("src/main.js", "two\n"), ("src/extra.js", "extra\n")]);
    lab.commit_in(&first, "second");
    write(&first, &[(".env", "A=changed\n"), ("notes.local", "mine\n"), ("dist/app.js", "built from two\n")]);
    lab.agentree(&["rm", "a"]);
    let second = lab.checkout("b");
    assert_eq!(lab.slots().len(), 1);
    assert_eq!(read(second.join("src/main.js")), "one\n");
    assert_eq!(read(second.join(".env")), "A=1\n");
    for left in ["src/extra.js", "notes.local", "dist/app.js"] {
        assert!(!second.join(left).exists(), "{left}");
    }
    assert_eq!(lab.git_in(&second, &["status", "--porcelain"]), "");
    assert_eq!(lab.git_in(&second, &["reflog"]).lines().count(), 1);
    lab.verify();
}

/// Such as one that a container has made as root. Git says so, but goes on with the other files.
#[cfg(unix)]
#[test]
fn a_checkout_is_not_taken_over_if_git_cannot_replace_a_file_in_it() {
    let lab = Lab::new(&[("web/a.txt", "one"), ("b.txt", "one")]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    lab.git(&["switch", "-q", "-c", "b"]);
    write(&lab.main, &[("web/a.txt", "two"), ("b.txt", "two")]);
    lab.commit("two");
    lab.git(&["switch", "-q", "main"]);
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o555);
    std::fs::set_permissions(lab.root().join("shop-2/web"), mode).unwrap();
    let said = lab.agentree(&["new", "b"]);
    let text = read(Path::new(said.out.trim_end()).join("web/a.txt"));
    assert_eq!((text.as_str(), said.err.contains("git cannot write web/a.txt\n")), ("two", true), "{}", said.err);
}

/// Such as what a tool has taken out of an archive.
#[test]
fn a_checkout_is_taken_over_although_a_file_in_it_is_from_1970() {
    let lab = shop();
    let file = std::fs::File::options().write(true).open(lab.main.join("README.md")).unwrap();
    file.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let said = lab.agentree(&["new", "b"]);
    assert!(lab.slots().len() == 1 && !said.err.contains("cannot write"), "{}", said.err);
}

#[test]
fn ignored_files_that_only_the_checkout_had_are_moved_aside() {
    let lab = shop();
    write(&lab.main, &[(".env", "A=1\n"), ("Makefile", "")]);
    lab.commit("how to build it");
    let top = lab.checkout("a");
    write(&top, &[("notes.local", "mine\n"), ("dist/app.js", "built\n")]);
    let said = lab.agentree(&["rm", "a"]);
    let kept = lab.main.join(".git/agentree/kept").join(top.file_name().unwrap());
    assert_eq!(names_in(&kept), ["notes.local"], "{}", said.err);
    assert!(said.err.contains("notes.local"), "{}", said.err);
}

/// As right after `agentree rm`, when the background process has not prepared it yet.
#[test]
fn a_checkout_that_was_just_given_back_keeps_its_path_for_the_next_branch_as_well() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "reuse-paths = true\n")]);
    let top = lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let mut slot = lab.slots().remove(0);
    slot["spent"] = true.into();
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    assert_eq!(lab.checkout("y"), top);
}

#[test]
fn files_of_two_branches_from_the_same_path_are_both_kept() {
    let lab = Lab::new(&[(".gitignore", "*.local\n"), ("agentree.toml", "reuse-paths = true\n")]);
    let places = ["a", "b"].map(|branch| {
        let top = lab.checkout(branch);
        write(&top, &[("notes.local", branch)]);
        lab.agentree(&["rm", branch]);
        lab.settle();
        top
    });
    assert_eq!(places[0], places[1]);
    let kept = lab.main.join(".git/agentree/kept");
    let dirs = names_in(&kept).into_iter().filter(|name| !name.ends_with(".json"));
    let notes: Vec<String> = dirs.map(|dir| read(kept.join(dir).join("notes.local"))).collect();
    assert_eq!(notes, ["a", "b"]);
}

/// They can be in a directory with other files, in a build result, or next to a file that git has.
#[test]
fn caches_that_the_settings_name_stay_for_the_next_branch_and_are_nobodys_work() {
    let rules = "data\ndist\nmodels/*\n!models/.gitkeep\n";
    let lab = Lab::new(&[(".gitignore", rules), ("models/.gitkeep", ""), ("a.js", "")]);
    // The directory around the project does not count, whatever its name is.
    let above = lab.root().file_name().unwrap().to_str().unwrap();
    let config = format!("[files]\ncache = [\"data/fetched\", \"dist/images\", \"models\", \"{above}\"]\n");
    write(&lab.main, &[("agentree.toml", &config), ("data/a", "main"), ("dist/app.js", "main")]);
    let add = |top: &Path, [one, two, three]: [&str; 3]| write(top, &[(one, ""), (two, ""), (three, "")]);
    let (base, new) = (
        ["data/fetched/base", "dist/images/base", "models/base"],
        ["data/fetched/new", "dist/images/new", "models/new"],
    );
    let has = |top: &Path, paths: [&str; 3]| paths.iter().all(|path| top.join(path).exists());
    add(&lab.main, base);
    lab.commit("settings");
    let first = lab.checkout("a");
    assert!(has(&first, base));
    add(&first, new);
    write(&first, &[("data/a", "WORK"), ("a.js", "changed")]);
    lab.commit_in(&first, "other sources");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let kept = lab.main.join(".git/agentree/kept/shop-1");
    assert_eq!([names_in(&kept), names_in(&kept.join("data"))], [["data"], ["a"]]);
    let second = lab.checkout("b");
    assert!(has(&second, base) && has(&second, new));
    assert_eq!((lab.slots().len(), read(second.join("data/a"))), (1, "main".to_owned()));
}

/// The rule for git counts in all checkouts, so it must not hide more than that.
#[test]
fn packages_that_a_branch_does_not_ignore_are_hidden_but_not_what_is_new_next_to_them() {
    let lab = Lab::new(&[("node_modules/own/index.js", "")]);
    lab.git(&["branch", "other"]);
    write(&lab.main, &[(".gitignore", "node_modules\n")]);
    lab.git(&["rm", "-q", "--cached", "node_modules/own/index.js"]);
    lab.commit("rules");
    write(&lab.main, &[("node_modules/a/index.js", "")]);
    let top = lab.checkout("other");
    assert!(top.join("node_modules/a/index.js").exists());
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    write(&top, &[("node_modules/new", "")]);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? node_modules/new");
}

/// The rule for git would hide what somebody adds to them.
#[test]
fn packages_are_not_hidden_if_another_branch_has_files_there() {
    let lab = Lab::new(&[("package.json", "{}")]);
    lab.git(&["branch", "other"]);
    let deployed = lab.checkout("deployed");
    write(&deployed, &[("node_modules/own/index.js", "")]);
    lab.commit_in(&deployed, "packages");
    write(&lab.main, &[(".gitignore", "node_modules\n")]);
    lab.commit("rules");
    write(&lab.main, &[("node_modules/a/index.js", "")]);
    let said = lab.agentree(&["new", "other"]);
    assert!(
        said.err.contains("git shows it as new, because this branch does not ignore it: node_modules"),
        "{}",
        said.err
    );
    assert!(Path::new(said.out.trim_end()).join("node_modules/a/index.js").exists());
    write(&deployed, &[("node_modules/own/new.js", "")]);
    assert_eq!(lab.git_in(&deployed, &["status", "--porcelain"]), "?? node_modules/own/new.js");
}

#[test]
fn settings_that_a_branch_does_not_want_to_ignore_are_left_out() {
    let lab = Lab::new(&[(".gitignore", "!.env.local\n")]);
    lab.git(&["branch", "other"]);
    write(&lab.main, &[(".gitignore", ".env*\n")]);
    lab.commit("rules");
    write(&lab.main, &[(".env.local", "SECRET=1\n")]);
    let said = lab.agentree(&["new", "other"]);
    assert!(said.err.contains("not copied, because this branch does not ignore it: .env.local"), "{}", said.err);
    assert_eq!(lab.git_in(Path::new(said.out.trim_end()), &["status", "--porcelain"]), "");
}

/// Git ignores only these files there, so the directories are those of the project, whatever they are called.
#[test]
fn a_file_that_the_team_has_not_listed_is_not_copied_out_of_a_directory_with_the_name_of_a_build_result() {
    let rules = ".env.local\nbuild/*.p12\nlib/*.local.json\npublic/uploads/\ntarget/*.csv\n";
    let of_project = [("build/icon.png", ""), ("lib/a.js", ""), ("public/index.html", ""), ("target/readme.md", "")];
    let lab = Lab::new(&[(".gitignore", rules), (".worktreeinclude", ".env.local\n"), ("package.json", "{}")]);
    write(&lab.main, &of_project);
    lab.commit("directories of the project");
    write(&lab.main, &[(".env.local", ""), ("build/signing.p12", ""), ("lib/config.local.json", "")]);
    write(&lab.main, &[("public/uploads/passport.png", ""), ("target/customers.csv", "")]);
    let own = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
    lab.agentree(&["adopt", own.to_str().unwrap()]);
    for top in [lab.checkout("x"), own] {
        let ignored = lab.git_in(&top, &["ls-files", "--others", "--ignored", "--exclude-standard"]);
        assert_eq!(ignored, ".env.local");
    }
}

/// Without them, nothing works, and they hold no secrets.
#[test]
fn packages_that_a_branch_does_not_want_to_ignore_are_there_and_named_in_a_note() {
    let lab = Lab::new(&[(".gitignore", "!node_modules/\n!.env\n")]);
    lab.git(&["branch", "other"]);
    write(&lab.main, &[(".gitignore", "node_modules/\n.env\n")]);
    lab.commit("rules");
    write(&lab.main, &[("node_modules/a/index.js", ""), (".env", "SECRET=1\n")]);
    let said = lab.agentree(&["new", "other"]);
    let top = PathBuf::from(said.out.trim_end());
    assert_eq!(names_in(&top), [".git", ".gitignore", "node_modules"]);
    assert!(top.join("node_modules/a/index.js").exists());
    for note in ["not copied, because this branch does not ignore it: .env\n", "git shows it as new"] {
        assert_eq!(said.err.matches(note).count(), 1, "{note}: {}", said.err);
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_the_team_has_not_listed_is_not_missed() {
    let lab = Lab::new(&[(".gitignore", "uploads/\n*.pem\n"), (".worktreeinclude", "uploads/logo.png\nmy.pem\n")]);
    write(&lab.main, &[("uploads/logo.png", ""), ("uploads/private.png", ""), ("my.pem", ""), ("key.pem", "")]);
    for name in ["uploads/private.png", "my.pem", "key.pem"] {
        std::fs::set_permissions(lab.main.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    }
    let said = lab.agentree(&["new", "x"]);
    assert!(said.err.contains("cannot copy my.pem: Permission denied"), "{}", said.err);
}

#[test]
fn files_to_skip_are_not_copied_even_if_git_ignores_them_one_by_one() {
    let config = "[files]\nskip = [\"data/raw\"]\n";
    let rules = "data/raw/*\n!data/raw/.gitkeep\n";
    let lab = Lab::new(&[(".gitignore", rules), ("data/raw/.gitkeep", ""), ("agentree.toml", config)]);
    write(&lab.main, &[("data/raw/big.csv", "1"), ("data/raw/deep/b.csv", "2")]);
    for branch in ["a", "b"] {
        assert_eq!(names_in(&lab.checkout(branch).join("data/raw")), [".gitkeep"], "{branch}");
        lab.agentree(&["rm", branch]);
    }
    lab.settle();
    assert_eq!(lab.slots().len(), 1, "the second branch has got the checkout of the first");
}

#[test]
fn files_to_skip_do_not_stay_in_a_used_checkout() {
    let lab = Lab::new(&[(".gitignore", "data/\n*.pem\n")]);
    write(&lab.main, &[("data/customers.csv", ""), ("data/open", ""), ("my.pem", ""), ("prod.pem", "")]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    write(&lab.main, &[("agentree.toml", "[files]\nskip = [\"data/customers.csv\", \"prod.pem\"]\n")]);
    lab.commit("settings");
    let top = lab.checkout("b");
    assert_eq!(names_in(&top), [".git", ".gitignore", "agentree.toml", "data", "my.pem"]);
    assert_eq!((names_in(&top.join("data")), lab.slots().len()), (vec!["open".to_owned()], 1));
}

#[cfg(unix)]
#[test]
fn what_cannot_be_copied_is_named_in_a_note() {
    let config = "[files]\nskip = [\"data/skipped\"]\n";
    let lab = Lab::new(&[(".gitignore", "data\n"), ("agentree.toml", config)]);
    write(&lab.main, &[("data/open", ""), ("data/key", ""), ("data/closed/table", ""), ("data/skipped/x", "")]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    let set_modes = |mode| {
        for name in ["key", "closed", "skipped"] {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(lab.main.join("data").join(name), mode).unwrap();
        }
    };
    set_modes(0o000);
    // The first of them gets the checkout of the branch before, the second a new one.
    let made = ["b", "c"].map(|branch| lab.agentree(&["new", branch]));
    set_modes(0o755);
    for said in made {
        assert!(said.err.contains("cannot copy data/closed, data/key: Permission denied"), "{}", said.err);
        let data = PathBuf::from(said.out.trim_end()).join("data");
        assert_eq!(["open", "key", "closed/table"].map(|name| data.join(name).exists()), [true, false, false]);
    }
    assert_eq!(lab.slots().len(), 2);
}

#[cfg(unix)]
#[test]
fn a_worktree_that_appears_in_the_main_checkout_while_it_is_copied_is_left_out() {
    use common::{path_with, say, write_program};
    let lab = Lab::new(&[(".gitignore", ".worktrees/\n"), ("a.txt", "")]);
    let path = std::env::var_os("PATH").unwrap();
    let git = std::env::split_paths(&path).map(|dir| dir.join("git")).find(|git| git.exists()).unwrap();
    // Somebody else makes one when agentree asks git for its own, just before the main checkout is copied.
    let script =
        "case \"$*\" in *'worktree add --quiet --lock'*) GIT worktree add -q .worktrees/other;; esac\nexec GIT \"$@\"";
    let programs = lab.root().join("bin");
    write_program(&programs, "git", &script.replace("GIT", git.to_str().unwrap()), "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "x"]).env("PATH", path_with(&programs)));
    assert!(lab.main.join(".worktrees/other/a.txt").exists(), "{}", said.err);
    assert_eq!(names_in(&Path::new(said.out.trim_end()).join(".worktrees")), Vec::<String>::new());
}

#[test]
fn a_shared_directory_is_there_without_a_change_for_git() {
    // Only the first of these rules covers a link.
    for rule in ["models", "models/", "models/*"] {
        let lab = Lab::new(&[(".gitignore", rule), ("agentree.toml", "[files]\nshare = [\"models/\"]\n")]);
        write(&lab.main, &[("models/base", "weights")]);
        for branch in ["a", "b"] {
            let top = lab.checkout(branch);
            assert_eq!(read(top.join("models/base")), "weights", "{rule}, {branch}");
            assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "{rule}, {branch}");
            lab.agentree(&["rm", branch]);
        }
        lab.settle();
        let slots = lab.slots();
        assert_eq!(slots.len(), 1, "{rule}: {slots:?}");
        lab.verify();
    }
}

#[test]
fn sharing_hides_nothing_in_the_main_checkout() {
    let lab = Lab::new(&[("agentree.toml", "[files]\nshare = [\"linked\", \"models\", \"notes.md\"]\n")]);
    write(&lab.main, &[("../elsewhere/x", ""), ("models/base", "weights"), ("notes.md", "")]);
    link(&lab.root().join("elsewhere"), &lab.main.join("linked"));
    let before = lab.git(&["status", "--porcelain"]);
    let said = lab.agentree(&["new", "a"]);
    assert_eq!(lab.git(&["status", "--porcelain"]), before);
    for name in ["linked", "notes.md"] {
        assert!(said.err.contains(&format!("{name} was left out")), "{}", said.err);
    }
}

/// Git hides such a link on every branch, so nobody would see that all checkouts change the same files.
#[test]
fn a_used_checkout_has_no_link_to_what_is_not_shared_any_more() {
    let kinds =
        [("models", "models/\n"), ("models", "*.bin\n"), (".next/cache", ".next/\n"), (".turbo/cache", ".turbo/\n")];
    for (path, rules) in kinds {
        for is_skipped in [false, true] {
            let config = |key: &str| format!("[files]\n{key} = [\"{path}\"]\n");
            let lab = Lab::new(&[(".gitignore", rules), ("agentree.toml", &config("share"))]);
            let file = format!("{path}/base.bin");
            write(&lab.main, &[(&file, "weights")]);
            lab.checkout("a");
            lab.agentree(&["rm", "a"]);
            lab.settle();
            write(&lab.main, &[("agentree.toml", &if is_skipped { config("skip") } else { String::new() })]);
            lab.commit("settings");
            let top = lab.checkout("b");
            // Nothing is copied into a cache that was there before.
            let is_right = top.join(&file).exists() != is_skipped || path == ".turbo/cache";
            assert!(is_right, "{path}, {rules}, {is_skipped}");
            write(&top, &[(&file, "changed")]);
            assert_eq!(read(lab.main.join(&file)), "weights", "{path}, {rules}, {is_skipped}");
            assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "{path}, {rules}, {is_skipped}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_link_to_what_is_not_shared_any_more_stays_if_somebody_has_committed_it() {
    let lab = Lab::new(&[(".gitignore", "models/\n"), ("agentree.toml", "[files]\nshare = [\"models\"]\n")]);
    write(&lab.main, &[("models/base.bin", "weights")]);
    let top = lab.checkout("a");
    lab.git_in(&top, &["add", "--force", "models"]);
    lab.git_in(&top, &["commit", "-q", "-m", "link"]);
    lab.agentree(&["rm", "a"]);
    lab.settle();
    write(&lab.main, &[("agentree.toml", "")]);
    assert_eq!(lab.git_in(&lab.checkout("a"), &["status", "--porcelain"]), "");
    assert_eq!(lab.slots().len(), 1);
}

/// The directory is somewhere else, so all that is in it belongs to somebody else.
#[cfg(unix)]
#[test]
fn a_link_in_a_directory_to_which_a_tracked_link_leads_stays_even_if_it_is_shared() {
    let lab = Lab::new(&[("agentree.toml", "[files]\nshare = [\"data/models\"]\n")]);
    let disk = lab.root().join("disk");
    write(&disk, &[("notes", "")]);
    link(&lab.root().join("models"), &disk.join("models"));
    link(&disk, &lab.main.join("data"));
    lab.commit("link");
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    lab.checkout("b");
    assert!(disk.join("models").is_symlink());
}

/// Whoever links for himself what agentree does not copy needs the link.
#[test]
fn adopt_replaces_a_link_to_what_is_not_shared_any_more_by_a_copy_but_not_if_that_is_to_be_skipped() {
    for is_skipped in [false, true] {
        let lab = Lab::new(&[(".gitignore", "*.bin\n"), ("agentree.toml", "[files]\nshare = [\"models\"]\n")]);
        write(&lab.main, &[("models/base.bin", "weights")]);
        let own = lab.root().join("by-hand");
        lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
        lab.agentree(&["adopt", own.to_str().unwrap()]);
        lab.agentree(&["rm", own.to_str().unwrap()]);
        lab.settle();
        let settings = if is_skipped { "[files]\nskip = [\"models\"]\n" } else { "" };
        write(&lab.main, &[("agentree.toml", settings)]);
        lab.agentree(&["adopt", own.to_str().unwrap()]);
        let is_link = own.join("models").is_symlink();
        assert_eq!((is_link, read(own.join("models/base.bin"))), (is_skipped, "weights".to_owned()), "{is_skipped}");
    }
}

/// The main checkout ignores also links, the branch `release` only directories.
#[test]
fn a_shared_file_or_directory_stays_hidden_when_somebody_checks_out_another_branch() {
    let config = "[files]\nshare = [\"models\", \"app.db\"]\n";
    let lab = Lab::new(&[(".gitignore", "models/\n"), ("agentree.toml", config)]);
    lab.git(&["branch", "release"]);
    write(&lab.main, &[(".gitignore", "models\napp.db\n")]);
    lab.commit("rules");
    write(&lab.main, &[("models/base", "weights"), ("app.db", "")]);
    let top = lab.checkout("x");
    lab.git_in(&top, &["switch", "-q", "release"]);
    assert_eq!(read(top.join("models/base")), "weights");
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

/// Because somebody has protected the list, or uses the same one for all of his repositories. On Windows, git takes the
/// link for a directory, which the rule of the project covers.
#[cfg(unix)]
#[test]
fn a_directory_is_shared_only_if_git_can_be_told_to_ignore_the_link() {
    for is_link in [false, true] {
        let config = "dir = \".checkouts\"\n[files]\nshare = [\"models\"]\n";
        let lab = Lab::new(&[(".gitignore", "models/\n"), ("agentree.toml", config)]);
        write(&lab.main, &[("models/base", "weights"), ("../my-rules", "*.swp\n")]);
        let (list, mine) = (lab.main.join(".git/info/exclude"), lab.root().join("my-rules"));
        if is_link {
            std::fs::remove_file(&list).unwrap();
            link(&mine, &list);
        } else {
            std::fs::copy(&mine, &list).unwrap();
        }
        let protect = |is_protected| {
            let mut permissions = std::fs::metadata(&list).unwrap().permissions();
            permissions.set_readonly(is_protected && !is_link);
            std::fs::set_permissions(&list, permissions).unwrap();
        };
        protect(true);
        let own = lab.root().join("by-hand");
        lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
        let made = [lab.agentree(&["new", "x"]), lab.agentree(&["adopt", own.to_str().unwrap()])];
        protect(false);
        assert!(made[0].err.contains("git shows /.checkouts as new unless you add that"), "{}", made[0].err);
        for said in made {
            assert!(
                said.err.contains("models was left out") && said.err.contains("/models to .gitignore"),
                "{}",
                said.err
            );
            assert!(!Path::new(said.out.trim_end()).join("models").exists(), "{is_link}");
        }
        assert_eq!(read(&mine), "*.swp\n");
        // Whoever follows the advice gets the link.
        write(&lab.main, &[(".gitignore", "/models\n")]);
        lab.commit("rules");
        protect(true);
        let top = lab.checkout("y");
        protect(false);
        assert_eq!(read(top.join("models/base")), "weights");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    }
}

/// As `adopt` leaves it if it is interrupted.
#[cfg(unix)]
#[test]
fn adopt_hides_a_link_to_the_main_checkout_that_is_there_already() {
    let lab = Lab::new(&[(".gitignore", "models/\n"), ("agentree.toml", "[files]\nshare = [\"models\"]\n")]);
    write(&lab.main, &[("models/base", "weights")]);
    let own = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
    link(&lab.main.join("models"), &own.join("models"));
    assert_eq!(lab.git_in(&own, &["status", "--porcelain"]), "?? models");
    lab.agentree(&["adopt", own.to_str().unwrap()]);
    assert_eq!(lab.git_in(&own, &["status", "--porcelain"]), "");
}

/// The main checkout has the same directories, but nothing in them is copied.
#[test]
fn what_a_branch_tracks_in_a_directory_that_is_skipped_or_shared_stays() {
    let config = "[files]\nskip = [\"data/raw\"]\nshare = [\"data/models\"]\n";
    let lab = Lab::new(&[(".gitignore", "data/\n"), ("agentree.toml", config)]);
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &[("data/raw/a", ""), ("data/models/a", "")]);
    lab.git(&["add", "--force", "data"]);
    lab.git(&["commit", "-q", "-m", "data"]);
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("data/raw/b", ""), ("data/models/b", "")]);
    for is_used in [false, true] {
        let top = lab.checkout("other");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "in a used checkout: {is_used}");
        lab.agentree(&["rm", "other"]);
    }
}

#[test]
fn a_directory_with_tracked_files_is_not_replaced_by_a_link() {
    let (rules, tracked) = ((".gitignore", "models/*\n!models/.gitkeep\n"), ("models/.gitkeep", ""));
    let config = ("agentree.toml", "[files]\nshare = [\"models\", \"lib/models\"]\n");
    let (library, lab) = (Lab::new(&[rules, tracked]), Lab::new(&[rules, tracked, config]));
    write(lab.root(), &[("gitconfig", "[protocol \"file\"]\n\tallow = always\n")]);
    lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "lib"]);
    lab.commit("submodule");
    write(&lab.main, &[("models/base", "weights"), ("lib/models/base", "weights")]);
    let own = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
    // Git has made this worktree without the submodule.
    for command in [["new", "a"], ["new", "b"], ["adopt", own.to_str().unwrap()]] {
        let said = lab.agentree(&command);
        let top = PathBuf::from(said.out.trim_end());
        assert_eq!(said.err.matches("models was left out").count(), 2, "{}", said.err);
        assert!(top.join("lib/models/.gitkeep").exists(), "{command:?}");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "{command:?}");
        lab.agentree(&["rm", command[1]]);
    }
}

#[test]
fn a_directory_in_a_submodule_is_shared_with_a_worktree_that_git_has_made_without_the_submodule() {
    let library = Lab::new(&[(".gitignore", "models\n")]);
    let lab = Lab::new(&[("agentree.toml", "[files]\nshare = [\"lib/models\"]\n")]);
    write(lab.root(), &[("gitconfig", "[protocol \"file\"]\n\tallow = always\n")]);
    lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "lib"]);
    lab.commit("submodule");
    write(&lab.main, &[("lib/models/base", "weights")]);
    let top = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    let said = lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(read(top.join("lib/models/base")), "weights", "{}", said.err);
    assert!(!said.err.contains("left out") && top.join("lib/.gitignore").exists(), "{}", said.err);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

#[test]
fn after_a_change_of_the_rules_for_line_ends_only_the_files_concerned_are_written_again() {
    let lab = Lab::new(&[(".gitattributes", "* text eol=lf\n"), ("a.txt", "one\n"), ("run.bat", "one\n")]);
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &[(".gitattributes", "* text eol=lf\n*.bat eol=crlf\n")]);
    lab.commit("rules");
    lab.git(&["switch", "-q", "main"]);
    let time = |top: &Path| std::fs::metadata(top.join("a.txt")).unwrap().modified().unwrap();
    let before = time(&lab.checkout("a"));
    lab.agentree(&["rm", "a"]);
    let top = lab.checkout("other");
    assert_eq!(lab.slots().len(), 1, "it is the same checkout");
    assert_eq!((read(top.join("a.txt")), read(top.join("run.bat"))), ("one\n".into(), "one\r\n".into()));
    assert_eq!(time(&top), before);
}

#[test]
fn uncommitted_work_is_kept_and_comes_back() {
    let lab = shop();
    let top = lab.checkout("a");
    write(&top, &[("src/main.js", "half done\n"), ("idea.txt", "idea\n")]);
    let said = lab.agentree(&["rm", "a"]);
    assert!(said.err.contains("2 uncommitted files"), "{}", said.err);
    // The branch is free for others in the meantime.
    lab.git(&["switch", "-q", "a"]);
    lab.git(&["switch", "-q", "main"]);
    assert_eq!(lab.checkout("a"), top);
    assert_eq!(read(top.join("src/main.js")), "half done\n");
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "a");
    lab.verify();
}

#[test]
fn a_branch_without_commits_is_deleted_with_its_checkout() {
    let lab = shop();
    lab.checkout("a");
    let said = lab.agentree(&["rm", "a"]);
    assert!(said.err.contains("no commits of its own"), "{}", said.err);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "main");
}

#[test]
fn a_branch_that_existed_before_is_never_deleted() {
    let lab = shop();
    lab.git(&["branch", "a"]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "a\nmain");
}

#[test]
fn rm_names_the_branch_that_was_really_checked_out() {
    let lab = shop();
    let top = lab.checkout("a");
    lab.git_in(&top, &["switch", "-q", "-c", "other"]);
    write(&top, &[("more.js", "")]);
    lab.commit_in(&top, "more");
    let said = lab.agentree(&["rm", "a"]);
    assert!(said.err.contains("branch other kept"), "{}", said.err);
    assert!(lab.git(&["branch", "--format=%(refname:short)"]).contains("other"));
}

#[test]
fn a_commit_without_a_branch_survives() {
    let lab = shop();
    let top = lab.checkout("a");
    lab.git_in(&top, &["switch", "-q", "--detach"]);
    write(&top, &[("more.js", "")]);
    lab.commit_in(&top, "more");
    let commit = lab.git_in(&top, &["rev-parse", "HEAD"]);
    let said = lab.agentree(&["rm", "a"]);
    assert!(said.err.contains("a commit without a branch"), "{}", said.err);
    assert!(lab.git(&["for-each-ref", "refs/agentree"]).contains(&commit));
}

#[test]
fn purge_deletes_everything_but_the_branch() {
    let lab = shop();
    let top = lab.checkout("a");
    write(&top, &[("src/main.js", "done\n")]);
    lab.commit_in(&top, "work");
    write(&top, &[("src/main.js", "half done\n")]);
    lab.agentree(&["rm", "--purge", "a"]);
    lab.settle();
    assert!(!top.exists());
    assert!(lab.slots().is_empty());
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "a\nmain");
    lab.verify();
}

#[test]
fn purge_deletes_a_branch_without_commits_of_its_own() {
    let lab = shop();
    write(&lab.checkout("a"), &[("src/main.js", "half done\n")]);
    lab.agentree(&["rm", "--purge", "a"]);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "main");
}

#[test]
fn parallel_requests_get_checkouts_of_their_own() {
    let lab = shop();
    let mut tops: Vec<PathBuf> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|n| {
                (
                    n,
                    scope.spawn({
                        let lab = &lab;
                        move || lab.checkout(&format!("b{n}"))
                    }),
                )
            })
            .collect();
        threads
            .into_iter()
            .map(|(n, thread)| {
                let top = thread.join().unwrap();
                assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), format!("b{n}"));
                assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
                top
            })
            .collect()
    });
    tops.sort();
    tops.dedup();
    assert_eq!(tops.len(), 8);
    let mut ports: Vec<_> = lab.slots().iter().map(|slot| slot["base_port"].as_u64()).collect();
    ports.sort();
    ports.dedup();
    assert_eq!(ports.len(), 8);
    lab.verify();
}

/// What several people get who ask for the same branch at the same time.
fn ask_together(lab: &Lab, branch: &str) -> Vec<PathBuf> {
    let mut tops: Vec<PathBuf> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..6).map(|_| scope.spawn(|| lab.checkout(branch))).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    tops.dedup();
    tops
}

#[test]
fn parallel_requests_for_one_branch_get_the_same_checkout() {
    let lab = shop();
    assert_eq!(ask_together(&lab, "a").len(), 1);
    assert_eq!(lab.slots().len(), 1);
    lab.verify();
}

#[test]
fn parallel_requests_for_a_branch_with_kept_work_get_the_same_checkout() {
    let lab = shop();
    let top = lab.checkout("a");
    for _ in 0..3 {
        write(&top, &[("idea.txt", "")]);
        lab.agentree(&["rm", "a"]);
        assert_eq!(ask_together(&lab, "a"), std::slice::from_ref(&top));
    }
}

#[test]
fn clones_that_keep_their_checkouts_in_the_same_directory_do_not_disturb_each_other() {
    let origin = shop();
    write(&origin.main, &[("agentree.toml", &format!("dir = {:?}\n", origin.root().join("trees")))]);
    origin.commit("settings");
    let clones = [(); 2].map(|()| Lab::clone_of(&origin.main));
    for branch in ["a", "b", "c", "d"] {
        let tops = std::thread::scope(|scope| {
            let threads = clones.each_ref().map(|lab| scope.spawn(|| lab.checkout(branch)));
            threads.map(|thread| thread.join().unwrap())
        });
        assert_ne!(tops[0], tops[1]);
        for (lab, top) in clones.iter().zip(tops) {
            assert_eq!(lab.git_in(&top, &["status", "--porcelain", "--branch"]), format!("## {branch}"));
        }
    }
    clones.iter().for_each(Lab::verify);
}

#[test]
fn a_request_that_fails_leaves_no_directory() {
    // Without the first, git cannot make a worktree. Without the second, there are no ports.
    for obstacle in ["shop/.git/worktrees", "home"] {
        let lab = shop();
        write(lab.root(), &[(obstacle, "not a directory")]);
        assert_ne!(lab.agentree_in(&lab.main, &["new", "a"]).code, 0, "{obstacle}");
        assert!(!names_in(lab.root()).iter().any(|name| name.starts_with("shop-")), "{obstacle}");
        std::fs::remove_file(lab.root().join(obstacle)).unwrap();
        lab.checkout("a");
        lab.verify();
    }
}

#[test]
fn many_checkouts_can_come_and_go_at_the_same_time() {
    let lab = shop();
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let lab = &lab;
            scope.spawn(move || {
                for round in 0..5 {
                    let branch = format!("w{worker}-{round}");
                    let top = lab.checkout(&branch);
                    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), branch);
                    assert_eq!(names_in(&top), [".git", ".gitignore", "README.md", "src"]);
                    write(&top, &[("dist/out.js", &branch)]);
                    lab.agentree(&["rm", &branch]);
                }
            });
        }
    });
    lab.verify();
    assert!(lab.slots().len() <= 8, "{} checkouts for 4 users", lab.slots().len());
}

/// Most versions of git compare only whole seconds, so this is easy to get wrong.
#[test]
fn git_notices_an_edit_right_after_the_checkout_was_made() {
    let lab = Lab::new(&[(".gitignore", "target\n"), ("a.txt", "1\n")]);
    // Something that makes agentree care about times.
    write(&lab.main, &[("target/.rustc_info.json", "{}"), ("target/CACHEDIR.TAG", "")]);
    for branch in ["a", "b", "c"] {
        let top = lab.checkout(branch);
        write(&top, &[("a.txt", "2\n")]);
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M a.txt", "in a new checkout");
        lab.git_in(&top, &["checkout", "-q", "a.txt"]);
        lab.agentree(&["rm", branch]);
        let top = lab.checkout(&format!("{branch}-next"));
        write(&top, &[("a.txt", "3\n")]);
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M a.txt", "in a used checkout");
    }
}

/// Changes what agentree has written down about its only checkout.
fn rewrite_slot(lab: &Lab, change: impl Fn(&mut serde_json::Value)) {
    let mut slot = lab.slots().remove(0);
    change(&mut slot);
    let file = format!(".git/agentree/slots/{}.json", slot["id"].as_str().unwrap());
    std::fs::write(lab.main.join(file), slot.to_string()).unwrap();
}

#[test]
fn a_branch_gets_another_checkout_if_its_own_was_deleted_by_hand() {
    for is_interrupted in [false, true] {
        let lab = shop();
        let first = lab.checkout("a");
        lab.settle();
        // Windows deletes nothing that is in use.
        let gone = lab.root().join("gone");
        rename(&first, &gone);
        std::fs::remove_dir_all(gone).unwrap();
        let lock = std::fs::File::create(lab.main.join(".git/agentree/slots/shop-1.lock")).unwrap();
        if is_interrupted {
            // As if a request had been killed before git let go of the branch, and git were still at work.
            rewrite_slot(&lab, |slot| {
                slot["phase"] = "kept".into();
                slot["left"] = serde_json::json!({"branch": "a"});
            });
            lock.lock().unwrap();
        } else {
            // This is when agentree notices.
            lab.checkout("b");
        }
        let second = std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(500));
                // This fails on Windows if it is not locked.
                let _ = lock.unlock();
            });
            lab.checkout("a")
        });
        assert_eq!(lab.git_in(&second, &["branch", "--show-current"]), "a", "interrupted: {is_interrupted}");
    }
}

#[test]
fn checkouts_that_were_deleted_with_the_directory_above_them_are_in_the_way_of_nothing() {
    let lab = Lab::new(&[("agentree.toml", "dir = \"../trees\"\n")]);
    lab.checkout("a");
    lab.checkout("b");
    lab.agentree(&["rm", "b"]);
    lab.settle();
    let gone = lab.root().join("gone");
    rename(&lab.root().join("trees"), &gone);
    std::fs::remove_dir_all(gone).unwrap();
    // This makes the directory again.
    lab.checkout("c");
    lab.settle();
    lab.checkout("a");
    let mut states: Vec<_> = lab.list().iter().map(|slot| format!("{} {}", slot["name"], slot["state"])).collect();
    states.sort();
    assert_eq!(states, [r#""a" "missing""#, r#""a" "ready""#, r#""c" "ready""#]);
}

#[test]
fn an_unused_checkout_that_cannot_be_seen_is_not_counted() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let place = lab.root().join("shop-2");
    // This is how somebody tells git that a worktree is not always there.
    lab.git(&["worktree", "lock", place.to_str().unwrap()]);
    write(lab.root(), &[("far/notes.txt", "")]);
    rename(&place, &lab.root().join("far/away"));
    assert!(lab.list().is_empty(), "{:#?}", lab.list());
}

#[test]
fn a_worktree_that_was_deleted_with_git_is_forgotten_when_the_next_one_is_adopted() {
    // Some tools make and delete worktrees themselves. Zed also deletes the directory above. The second and the third of
    // these places may be on another volume than the repository, and not every system has them all.
    let places = [std::env::temp_dir(), env!("CARGO_TARGET_TMPDIR").into(), "/dev/shm".into()];
    for place in places.map(tempfile::tempdir_in).iter().flatten() {
        let lab = shop();
        let adopt = |name: &str| {
            let top = place.path().join(name).join(name);
            lab.git(&["worktree", "add", "-q", "-b", name, top.to_str().unwrap()]);
            lab.agentree(&["adopt", top.to_str().unwrap()]);
            top
        };
        let gone = ["a", "b"].map(adopt);
        gone.iter().for_each(|top| drop(lab.git(&["worktree", "remove", top.to_str().unwrap()])));
        std::fs::remove_dir(place.path().join("b")).unwrap();
        adopt("c");
        lab.settle();
        let left: Vec<_> = lab.slots().iter().map(|slot| slot["id"].clone()).collect();
        assert_eq!(left, ["c"], "in {place:?}");
    }
}

#[test]
fn a_checkout_with_work_is_forgotten_if_somebody_deletes_it_with_git() {
    let lab = shop();
    let top = lab.checkout("a");
    write(&top, &[("plan.md", "")]);
    lab.agentree(&["rm", "a"]);
    lab.git(&["worktree", "remove", "--force", top.to_str().unwrap()]);
    let said = lab.agentree(&["new", "a"]);
    assert!(!said.err.contains("note"), "{}", said.err);
}

#[test]
fn a_worktree_that_somebody_else_made_in_the_place_of_ours_is_left_alone() {
    for (is_free, is_old) in [(false, false), (false, true), (true, false), (true, true)] {
        let lab = shop();
        let mut top = lab.checkout("a");
        if is_free {
            lab.agentree(&["rm", "a"]);
            lab.settle();
            top = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
        }
        lab.git(&["worktree", "remove", "--force", top.to_str().unwrap()]);
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "mine"]);
        if is_old {
            rewrite_slot(&lab, |slot| slot["used"] = 1.into());
        }
        lab.checkout("b");
        lab.agentree_in(&lab.main, &["rm", "--purge", "a"]);
        lab.agentree_in(&lab.main, &["rm", "a"]);
        lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
        assert!(top.join("README.md").exists(), "free: {is_free}, old: {is_old}");
        assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "mine", "free: {is_free}, old: {is_old}");
    }
}

#[test]
fn nobody_waits_until_a_checkout_is_deleted_that_has_waited_too_long() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    // The background process is busy with something else.
    let busy = std::fs::File::create(lab.main.join(".git/agentree/cleaning.lock")).unwrap();
    busy.lock().unwrap();
    rewrite_slot(&lab, |slot| slot["used"] = 1.into());
    lab.agentree(&["new", "--fresh", "b"]);
    assert!(lab.slots().iter().any(|slot| slot["phase"] == "free"));
    // To close the file would not be enough: what other tests start at the same time has it open for a moment.
    let _ = busy.unlock();
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    lab.settle();
    assert_eq!(lab.slots().len(), 1);
}

#[test]
fn a_checkout_that_has_waited_too_long_stays_while_a_program_is_in_it() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let top = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
    let mut program = std::process::Command::new(if cfg!(windows) { "cmd" } else { "cat" });
    let mut program = program.current_dir(&top).stdin(std::process::Stdio::piped()).spawn().unwrap();
    rewrite_slot(&lab, |slot| slot["used"] = 1.into());
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    let is_there = top.exists();
    // It ends together with its input.
    program.wait().unwrap();
    assert!(is_there);
}

/// Leaves the free checkout as it is when agentree is killed while it renames it: the directory has its new name already,
/// and perhaps git's entry for it, too.
fn interrupt_renaming(lab: &Lab, has_entry: bool) {
    let old = lab.slots().into_iter().find(|slot| slot["phase"] == "free").unwrap();
    let (from, to) = (old["id"].as_str().unwrap(), "shop-9");
    let (path, entries) = (lab.root().join(to), lab.main.join(".git/worktrees"));
    std::fs::rename(old["path"].as_str().unwrap(), &path).unwrap();
    if has_entry {
        std::fs::rename(entries.join(from), entries.join(to)).unwrap();
    }
    let (mut spent, mut new) = (old.clone(), old.clone());
    spent["spent"] = true.into();
    for (name, value) in [("id", to), ("path", path.to_str().unwrap()), ("phase", "changing"), ("before", from)] {
        new[name] = value.into();
    }
    let slots = lab.main.join(".git/agentree/slots");
    std::fs::write(slots.join(format!("{from}.json")), spent.to_string()).unwrap();
    std::fs::write(slots.join(format!("{to}.json")), new.to_string()).unwrap();
}

#[test]
fn a_checkout_whose_renaming_was_interrupted_stays_only_if_somebody_has_worked_there() {
    for (has_entry, is_used) in [(false, false), (true, false), (false, true), (true, true)] {
        let lab = shop();
        lab.checkout("a");
        lab.checkout("b");
        lab.agentree(&["rm", "b"]);
        lab.settle();
        interrupt_renaming(&lab, has_entry);
        let top = lab.root().join("shop-9");
        if is_used {
            write(&top, &[("idea.txt", "")]);
        }
        // The background process may come first. It does not look after what was interrupted.
        lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
        lab.agentree(&["rm", "a"]);
        lab.checkout("c");
        lab.verify();
        assert_eq!(top.exists(), is_used, "with an entry: {has_entry}");
        if is_used {
            assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? idea.txt", "with an entry: {has_entry}");
        }
    }
}

#[test]
fn what_appears_in_the_place_of_a_deleted_checkout_is_left_alone() {
    let database = "[[database]]\nname = \"x\"\ncreate = \"exit 0\"\ndrop = \"exit 1\"\n";
    let lab = Lab::new(&[("agentree.toml", database)]);
    let top = lab.checkout("a");
    lab.agentree(&["rm", "--purge", "a"]);
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    assert_eq!(lab.slots()[0]["phase"], "trash", "the database could not be deleted");
    write(&top, &[("notes.txt", "mine")]);
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    assert_eq!(read(top.join("notes.txt")), "mine");
}

#[test]
fn a_commit_in_a_free_checkout_survives() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let free = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
    write(&free, &[("more.js", "")]);
    lab.commit_in(&free, "more");
    let commit = lab.git_in(&free, &["rev-parse", "HEAD"]);
    lab.checkout("b");
    lab.settle();
    let heads = lab.git(&["worktree", "list", "--porcelain"]);
    assert!(heads.contains(&commit) || lab.git(&["for-each-ref"]).contains(&commit), "{heads}");
}

#[test]
fn a_free_checkout_in_which_somebody_uses_a_branch_is_left_alone() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let free = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
    lab.git_in(&free, &["switch", "-q", "-c", "mine"]);
    lab.checkout("b");
    assert_eq!(lab.git_in(&free, &["branch", "--show-current"]), "mine");
}

#[test]
fn work_that_goes_on_in_a_checkout_that_was_given_up_is_not_deleted() {
    let lab = shop();
    let top = lab.checkout("a");
    write(&top, &[("idea.txt", "one")]);
    lab.agentree(&["rm", "a"]);
    rewrite_slot(&lab, |slot| slot["used"] = 1.into());
    write(&top, &[("idea.txt", "two")]);
    lab.checkout("b");
    lab.settle();
    assert_eq!(read(top.join("idea.txt")), "two");
}

#[cfg(unix)]
#[test]
fn the_process_that_examines_programs_does_not_wait_for_ever() {
    let lab = shop();
    let top = lab.root().join("silent");
    std::fs::create_dir(&top).unwrap();
    // Nobody will write to this pipe, so whoever reads it gets no answer.
    assert!(lab.command("mkfifo", &top).arg(".git").status().unwrap().success());
    let start = std::time::Instant::now();
    let mut process = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main).arg("prescan").arg(&top).spawn().unwrap();
    while process.try_wait().unwrap().is_none() {
        if start.elapsed().as_secs() > 20 {
            process.kill().unwrap();
            panic!("it is still there after 20 seconds");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_commit_without_a_branch_next_to_uncommitted_work_gets_a_name() {
    let lab = shop();
    let top = lab.checkout("a");
    lab.git_in(&top, &["switch", "-q", "--detach"]);
    write(&top, &[("more.js", "")]);
    lab.commit_in(&top, "more");
    let commit = lab.git_in(&top, &["rev-parse", "HEAD"]);
    write(&top, &[("idea.txt", "")]);
    lab.agentree(&["rm", "a"]);
    assert!(lab.git(&["for-each-ref", "refs/agentree"]).contains(&commit));
}

#[test]
fn a_checkout_with_a_part_of_the_files_is_used_again() {
    let lab = Lab::new(&[("src/a.txt", "x\n"), ("docs/b.txt", "y\n")]);
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let top = lab.checkout("b");
    assert_eq!((lab.slots().len(), names_in(&top)), (1, vec![".git".into(), "src".into()]));
}

/// The main checkout has other files by the time at which the next branch comes.
#[test]
fn a_checkout_has_the_same_part_of_the_files_as_the_main_checkout() {
    let lab = Lab::new(&[("src/a.txt", "x\n"), ("docs/b.txt", "y\n")]);
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    lab.git(&["sparse-checkout", "set", "--cone", "docs"]);
    assert_eq!(names_in(&lab.checkout("b")), [".git", "docs"]);
    lab.agentree(&["rm", "b"]);
    lab.settle();
    lab.git(&["sparse-checkout", "disable"]);
    assert_eq!(names_in(&lab.checkout("c")), [".git", "docs", "src"]);
}

/// What the main checkout ignores there would look like an edit.
#[test]
fn a_file_that_is_left_out_is_not_replaced_by_an_ignored_one() {
    let lab = Lab::new(&[("src/a.txt", "x\n")]);
    lab.git(&["switch", "-q", "-c", "shared"]);
    write(&lab.main, &[("conf/app.json", "{}\n")]);
    lab.commit("settings for everybody");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[(".gitignore", "conf\n"), ("conf/app.json", "{\"port\": 1}\n")]);
    lab.commit("settings of each one");
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    assert_eq!(lab.git_in(&lab.checkout("shared"), &["status", "--porcelain"]), "");
}

#[test]
fn a_secret_does_not_show_up_when_the_rule_that_covers_it_is_left_out() {
    let lab = Lab::new(&[(".gitignore", "conf/*\n"), ("a.txt", "")]);
    lab.git(&["switch", "-q", "-c", "open"]);
    write(&lab.main, &[(".gitignore", ""), ("conf/README", "")]);
    lab.commit("nothing is ignored");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("conf/.gitignore", "own/\n"), ("conf/own/.gitignore", "*.key\n"), ("conf/own/a.key", "KEY")]);
    assert_eq!(lab.git_in(&lab.checkout("open"), &["status", "--porcelain"]), "");
}

/// In the main checkout, git was told that there will be such a file.
#[test]
fn an_empty_file_that_the_branch_has_is_not_a_change() {
    let lab = shop();
    lab.git(&["switch", "-q", "-c", "a"]);
    write(&lab.main, &[("src/new.js", "")]);
    lab.commit("an empty file");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("src/new.js", "")]);
    lab.git(&["add", "--intent-to-add", "src/new.js"]);
    assert_eq!(lab.git_in(&lab.checkout("a"), &["status", "--porcelain"]), "");
}
