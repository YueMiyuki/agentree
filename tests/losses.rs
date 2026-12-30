//! What somebody has made in a checkout is not lost, whatever happens to the checkout: neither files nor commits nor data,
//! and not without a word either.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, copy_dir, database, delete, line, link, names_in, read, rename, write};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FILES: [(&str, &str); 3] = [
    (".gitignore", ".env\n*.local\ndata/\nstorage/\nnotes/\nexternal/\n.venv/\n.next\n/tmp/\n.go/\n"),
    ("a.txt", "one\n"),
    ("run.sh", "#!/bin/sh\n"),
];

fn shop() -> Lab {
    Lab::new(&FILES)
}

/// Makes what follows newer than what is there.
fn wait() {
    std::thread::sleep(Duration::from_millis(60));
}

/// Runs agentree in the main checkout and returns what it says, whatever comes of it.
fn say(lab: &Lab, args: &[&str]) -> String {
    let said = lab.agentree_in(&lab.main, args);
    println!("$ agentree {}\n{}[exit {}]", args.join(" "), said.err, said.code);
    said.err
}

/// Whether a text is anywhere below a directory, that of git included.
fn is_anywhere(dir: &Path, text: &str) -> bool {
    let has =
        |path: PathBuf| std::fs::read(path).is_ok_and(|bytes| bytes.windows(text.len()).any(|w| w == text.as_bytes()));
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|entry| match entry.file_type().unwrap() {
        kind if kind.is_dir() => is_anywhere(&entry.path(), text),
        kind => kind.is_file() && has(entry.path()),
    })
}

/// Changes the description of a checkout. `main` is the main checkout.
fn describe(main: &Path, id: &str, change: impl FnOnce(&mut serde_json::Value)) {
    let file = main.join(format!(".git/agentree/slots/{id}.json"));
    let mut slot = serde_json::from_str(&read(&file)).unwrap();
    change(&mut slot);
    std::fs::write(file, slot.to_string()).unwrap();
}

/// Lets days pass for a checkout.
fn older(main: &Path, id: &str, days: u64) {
    describe(main, id, |slot| slot["used"] = (slot["used"].as_u64().unwrap() - days * 86_400).into());
}

/// Keeps the background process busy with something else until the file is unlocked. To close it is not enough: what other
/// tests start at the same time has it open for a moment. Wine unlocks it, but reports an error.
fn keep_busy(lab: &Lab) -> std::fs::File {
    let lock = std::fs::File::create(lab.main.join(".git/agentree/cleaning.lock")).unwrap();
    lock.lock().unwrap();
    lock
}

/// Commits that no reference leads to.
fn unnamed(lab: &Lab) -> String {
    let found = lab.git(&["fsck", "--unreachable", "--no-reflogs", "--no-progress"]);
    found.lines().filter(|line| line.contains("commit")).collect::<Vec<_>>().join("\n")
}

/// The command that agentree advises after some words.
fn advice<'a>(said: &'a str, words: &str) -> &'a str {
    said.lines().find_map(|line| line.split_once(words)).unwrap_or_else(|| panic!("no {words:?} in {said}")).1
}

/// A database that is a file, on a server that can be off.
fn with_database(lab: &Lab) -> PathBuf {
    let server = lab.root().join("server");
    write(&server, &[("shop_dev", "seed\n"), ("is-on", "")]);
    let [_, _, create] = line(
        "test -e SERVER/is-on && cp SERVER/shop_dev SERVER/$AGENTREE_DB",
        r"if exist SERVER\is-on (copy SERVER\shop_dev SERVER\%AGENTREE_DB%) else (exit 1)",
    );
    let [_, _, drop] = line(
        "test -e SERVER/is-on && rm SERVER/$AGENTREE_DB",
        r"if exist SERVER\is-on (del SERVER\%AGENTREE_DB%) else (exit 1)",
    );
    let text = format!("[[database]]\nname = \"shop_dev\"\ncreate = '{create}'\ndrop = '{drop}'\n");
    write(&lab.main, &[("agentree.toml", &text.replace("SERVER", server.to_str().unwrap()))]);
    lab.commit("settings");
    server
}

/// A repository with a submodule `lib`.
fn with_submodule() -> (Lab, Lab) {
    Lab::with_submodule(&[(".gitignore", ".env\n"), ("lib.txt", "1\n")])
}

// Checkouts that cannot be seen from where agentree runs

/// Moves the main checkout into a directory `code`, which is returned.
fn move_into_code(lab: &mut Lab) -> PathBuf {
    let code = lab.root().join("code");
    std::fs::create_dir(&code).unwrap();
    rename(&lab.main, &code.join("shop"));
    lab.main = code.join("shop");
    code
}

/// Does something while nothing is beside the main checkout, as in a container that has only that.
fn while_hidden<T>(lab: &Lab, work: impl FnOnce() -> T) -> T {
    let [away, other] = ["away", "other"].map(|name| lab.root().with_file_name(name));
    lab.settle();
    rename(lab.root(), &away);
    std::fs::create_dir(lab.root()).unwrap();
    rename(&away.join("shop"), &lab.main);
    let result = work();
    lab.settle();
    rename(&lab.main, &away.join("shop"));
    rename(lab.root(), &other);
    rename(&away, lab.root());
    result
}

#[test]
fn a_checkout_that_cannot_be_seen_stays_as_it_is() {
    let mut lab = shop();
    let server = with_database(&lab);
    move_into_code(&mut lab);
    let [x, y, _] = ["x", "y", "z"].map(|branch| lab.checkout(branch));
    for top in [&x, &y] {
        write(top, &[("new.txt", "work\n")]);
        lab.git_in(top, &["add", "new.txt"]);
    }
    say(&lab, &["rm", "y"]);
    say(&lab, &["rm", "z"]);
    lab.settle();
    let slots =
        || -> BTreeMap<String, Value> { lab.slots().into_iter().map(|slot| (slot["id"].to_string(), slot)).collect() };
    let before = slots();
    let calls = [&["new", "a"], &["new", "x"], &["rm", "x"], &["new", "y"]];
    let said = while_hidden(&lab, || calls.map(|args| say(&lab, args)));
    let after: BTreeMap<_, _> = slots().into_iter().filter(|(id, _)| before.contains_key(id)).collect();
    assert_eq!(before, after);
    assert_eq!(lab.git_in(&x, &["status", "--porcelain", "--branch"]), "## x\nA  new.txt");
    assert_eq!(lab.git_in(&y, &["status", "--porcelain"]), "A  new.txt");
    let databases = names_in(&server).into_iter().filter(|name| name.starts_with("shop_dev_")).count();
    assert_eq!(databases, 4, "one for each branch, and one for the work of y");
    assert!(said[1..].iter().all(|text| text.contains("cannot be seen from here")), "{said:?}");
}

#[test]
fn a_worktree_that_is_locked_does_not_count_as_deleted() {
    let lab = shop();
    let top = lab.checkout("x");
    lab.git(&["worktree", "lock", top.to_str().unwrap()]);
    write(lab.root(), &[("away/a.txt", "")]);
    std::fs::rename(&top, lab.root().join("away/x")).unwrap();
    let said = say(&lab, &["new", "x"]);
    assert!(said.contains("cannot be seen from here"), "{said}");
}

/// Git forgets every worktree that it does not find. Other programs ask it to do that now and then.
#[test]
fn a_database_stays_if_the_directory_above_its_checkout_is_missing_or_another_one() {
    let places = ["a directory", "a directory on a volume", "a mounted volume"];
    for (place, is_kept) in places.into_iter().flat_map(|place| [(place, false), (place, true)]) {
        let lab = shop();
        let server = with_database(&lab);
        let config = format!("dir = \"../volume/trees\"\n{}", read(lab.main.join("agentree.toml")));
        write(&lab.main, &[("agentree.toml", &config)]);
        let top = lab.checkout("x");
        if is_kept {
            write(&top, &[("plan.md", "PLAN")]);
            say(&lab, &["rm", "x"]);
        }
        lab.settle();
        if place != "a directory" {
            // This is what agentree writes down then.
            describe(&lab.main, "shop-1", |slot| slot["within"] = json!([top.parent().unwrap(), "1"]));
        }
        let copy = names_in(&server).into_iter().find(|name| name.starts_with("shop_dev_")).unwrap();
        rename(&lab.root().join("volume"), &lab.root().join("away"));
        if place == "a mounted volume" {
            // There is also one where it is mounted.
            std::fs::create_dir_all(top.parent().unwrap()).unwrap();
        }
        lab.git(&["worktree", "prune"]);
        // The first one makes a directory in the place of the missing one.
        for branch in ["y", "z"] {
            say(&lab, &["new", branch]);
            lab.settle();
        }
        assert!(server.join(copy).exists(), "{place}, kept: {is_kept}: {:?}", lab.list());
    }
}

/// Somebody cleans up in a container that has only the repository.
fn prune_all(lab: &Lab) {
    while_hidden(lab, || lab.git(&["worktree", "prune"]));
}

#[test]
fn a_checkout_that_git_has_forgotten_goes_on_with_its_work_and_its_data() {
    let mut lab = shop();
    let server = with_database(&lab);
    move_into_code(&mut lab);
    let [x, y, _] = ["x", "y", "z"].map(|branch| lab.checkout(branch));
    write(&x, &[("run.sh", "mine")]);
    lab.git_in(&x, &["commit", "-qam", "mine"]);
    for top in [&x, &y] {
        write(top, &[("a.txt", "two"), ("new.txt", "work")]);
    }
    say(&lab, &["rm", "y"]);
    say(&lab, &["rm", "z"]);
    lab.settle();
    let data = names_in(&server);
    prune_all(&lab);
    let listed = lab.agentree(&["ls"]).out;
    assert!(listed.contains("git does not know it any more; to repair that: agentree new "), "{listed}");
    let said = say(&lab, &["adopt", x.to_str().unwrap()]);
    let id = advice(&said, "agentree new ");
    for (name, branch, top) in [(id, "x", &x), ("y", "y", &y)] {
        assert_eq!(lab.checkout(name), *top);
        let status = lab.git_in(top, &["status", "--porcelain", "--branch"]);
        assert_eq!(status, format!("## {branch}\n M a.txt\n?? new.txt"));
    }
    lab.settle();
    assert_eq!(names_in(&server), data);
    lab.checkout("w");
    assert_eq!(lab.slots().len(), 3, "the free one is used again");
}

#[test]
fn a_checkout_that_git_has_forgotten_does_not_take_its_branch_from_another_one() {
    let mut lab = shop();
    move_into_code(&mut lab);
    lab.checkout("x");
    prune_all(&lab);
    lab.git(&["worktree", "add", "-q", "../theirs", "x"]);
    let said = say(&lab, &["new", "x"]);
    assert!(said.contains("x is checked out in"), "{said}");
}

#[test]
fn work_is_not_put_on_a_branch_that_has_gone_on_since_although_git_has_forgotten_the_checkout() {
    let mut lab = shop();
    move_into_code(&mut lab);
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two")]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    older(&lab.main, "shop-1", 1);
    let theirs = lab.git(&["commit-tree", "-p", "x", "-m", "theirs", "x^{tree}"]);
    lab.git(&["update-ref", "refs/heads/x", &theirs]);
    prune_all(&lab);
    assert_ne!(lab.checkout("x"), top);
    assert_eq!(lab.git_in(&top, &["rev-parse", "HEAD"]), lab.git(&["rev-parse", "main"]));
}

/// Such as after somebody has copied the project to another disk.
#[test]
fn a_checkout_that_git_has_forgotten_is_forgotten_although_the_directory_above_it_is_another_one() {
    for (is_free, days, is_forgotten) in [(true, 0, true), (false, 1, false), (false, 31, true)] {
        let lab = shop();
        say(&lab, &["new", "x"]);
        say(&lab, &["new", "y"]);
        if is_free {
            say(&lab, &["rm", "x"]);
            lab.settle();
        }
        let id = if is_free { "shop-3" } else { "shop-1" };
        describe(&lab.main, id, |slot| slot["within"] = json!([lab.root(), "1"]));
        older(&lab.main, id, days);
        delete(&lab.root().join(id));
        lab.git(&["worktree", "prune"]);
        let said = say(&lab, &["new", "z"]);
        lab.settle();
        let is_known = lab.slots().iter().any(|slot| slot["id"] == id);
        assert_eq!(is_known, !is_forgotten, "free: {is_free}, {days} days");
        assert!(!said.contains("cannot be seen from here"), "the one of y can be seen: {said}");
    }
}

#[test]
fn a_checkout_that_was_given_back_stays_where_it_is_if_somebody_asks_for_another_one_there() {
    let lab = shop();
    let top = lab.checkout("x");
    let busy = keep_busy(&lab);
    say(&lab, &["rm", "x"]);
    let said = lab.agentree_in(&top, &["new", "y"]);
    let _ = busy.unlock();
    assert_eq!((said.code, top.exists()), (0, true), "{}", said.err);
}

/// Whoever has picked it was interrupted before looking whether somebody has worked there.
#[test]
fn work_in_a_free_checkout_stays_if_somebody_was_about_to_get_it() {
    for args in [&["adopt", "../shop-2"][..], &["rm", "y"], &["rm", "--purge", "y"]] {
        let lab = shop();
        lab.checkout("x");
        say(&lab, &["rm", "x"]);
        lab.settle();
        let plan = lab.root().join("shop-2/plan.md");
        write(&lab.root().join("shop-2"), &[("plan.md", "PLAN")]);
        describe(&lab.main, "shop-2", |slot| {
            slot["phase"] = "chosen".into();
            slot["lease"] = json!({ "name": "y", "since": 1, "commit": "0123456789012345678901234567890123456789" });
        });
        let said = say(&lab, args);
        assert!(!said.contains("--purge"), "{said}");
        say(&lab, &["new", "z"]);
        lab.settle();
        assert!(plan.exists(), "after {args:?}: {said}");
        let is_adopted = lab.list().iter().any(|slot| slot["name"] == "shop-2" && slot["state"] == "ready");
        assert_eq!(is_adopted, args[0] == "adopt", "{:?}", lab.list());
    }
}

// Commits

#[test]
fn a_branch_that_alone_leads_to_commits_is_not_deleted() {
    let lab = shop();
    let first = lab.checkout("a");
    write(&first, &[("a.txt", "work\n")]);
    lab.commit_in(&first, "work");
    say(&lab, &["rm", "a"]);
    say(&lab, &["new", "b", "--from", "a"]);
    lab.git_in(&lab.checkout("b"), &["branch", "-d", "a"]);
    say(&lab, &["rm", "b"]);
    say(&lab, &["new", "c"]);
    assert_eq!(unnamed(&lab), "", "nothing leads to these commits");
}

#[test]
fn a_branch_whose_log_alone_leads_to_a_commit_is_not_deleted() {
    for args in [&["rm", "x"][..], &["rm", "--purge", "x"]] {
        let lab = shop();
        let top = lab.checkout("x");
        lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "taken back by mistake"]);
        lab.git_in(&top, &["reset", "-q", "--hard", "main"]);
        let said = say(&lab, args);
        assert!(said.contains("branch kept") && said.contains(": git reflog show x\n"), "{said}");
        assert!(lab.git(&["reflog", "show", "x"]).contains("taken back by mistake"), "{said}");
        assert_eq!(lab.git(&["for-each-ref", "refs/agentree"]), "", "the log is enough");
    }
}

#[test]
fn a_branch_is_deleted_if_another_one_has_what_was_taken_back() {
    let lab = shop();
    let top = lab.checkout("x");
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "for later"]);
    lab.git_in(&top, &["branch", "later"]);
    lab.git_in(&top, &["reset", "-q", "--hard", "main"]);
    say(&lab, &["rm", "x"]);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "later\nmain");
}

/// Such as another hook of Claude Code, which runs at the same time.
#[cfg(unix)]
#[test]
fn a_branch_that_somebody_else_has_just_made_is_not_deleted() {
    let lab = shop();
    let faster =
        r#"PATH=$REAL_PATH; case " $* " in *" worktree add "*|*" branch "*) git branch x;; esac; exec git "$@""#;
    let programs = lab.root().join("bin");
    common::write_program(&programs, "git", faster, "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    command.env("REAL_PATH", std::env::var_os("PATH").unwrap()).env("PATH", common::path_with(&programs));
    assert_ne!(common::say(command.args(["new", "x"])).code, 0);
    assert_eq!(lab.git(&["branch", "--list", "x"]).trim(), "x");
}

/// Runs agentree in the main checkout with another program in the place of git. That one finds the real one in REAL_PATH.
#[cfg(unix)]
fn with_git(lab: &Lab, program: &str, args: &[&str]) -> common::Said {
    let programs = lab.root().join("bin");
    common::write_program(&programs, "git", program, "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    command.env("REAL_PATH", std::env::var_os("PATH").unwrap()).env("PATH", common::path_with(&programs));
    common::say(command.args(args))
}

/// That is a mistake in git, but agentree is what brings people to work in several checkouts.
#[cfg(unix)]
#[test]
fn a_version_of_git_that_loses_commits_is_mentioned_until_it_is_told_not_to() {
    let lab = shop();
    std::fs::write(lab.root().join("gitconfig"), "").unwrap();
    let is_mentioned = |version: &str, branch: &str| {
        let git = r#"PATH=$REAL_PATH; case "$* " in *" version "*) echo git version VERSION;; *) exec git "$@";; esac"#;
        with_git(&lab, &git.replace("VERSION", version), &["new", branch]).err.contains("maintenance.autoDetach false")
    };
    assert!(is_mentioned("2.54.1", "a"));
    assert!(!is_mentioned("2.55.0", "b"));
    lab.git(&["config", "maintenance.autoDetach", "false"]);
    assert!(!is_mentioned("2.54.1", "c"));
}

/// Such as one that somebody pushes from another clone.
#[cfg(unix)]
#[test]
fn a_commit_that_comes_when_its_branch_is_about_to_be_deleted_stays() {
    let lab = shop();
    lab.checkout("x");
    let faster = r#"PATH=$REAL_PATH; case "$* " in *" -D x "*|*"update-ref -d "*)
        git update-ref refs/heads/x $(git commit-tree -p x -m theirs x^{tree});; esac; exec git "$@""#;
    let said = with_git(&lab, faster, &["rm", "x"]).err;
    // Git does not look at a repository in which a checkout is just getting its new name.
    lab.settle();
    assert_eq!(unnamed(&lab), "", "nothing leads to this commit: {said}");
}

#[test]
fn a_commit_in_a_checkout_that_was_given_back_stays() {
    for is_moved in [false, true] {
        let lab = shop();
        lab.checkout("x");
        say(&lab, &["rm", "x"]);
        lab.settle();
        // A terminal stands there still.
        let place = lab.root().join("shop-2");
        write(&place, &[("a.txt", "two\n")]);
        lab.commit_in(&place, "one more fix");
        if is_moved {
            write(lab.root(), &[("far/away/notes.txt", "")]);
            rename(&place, &lab.root().join("far/away/mine"));
        }
        say(&lab, &["new", "y"]);
        assert_eq!(unnamed(&lab), "", "nothing leads to this commit, moved: {is_moved}");
    }
}

#[test]
fn a_commit_that_somebody_has_thrown_away_gets_no_name() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two\n")]);
    lab.commit_in(&top, "a mistake");
    say(&lab, &["rm", "x"]);
    lab.settle();
    lab.git(&["branch", "-q", "-D", "x"]);
    delete(&lab.root().join("shop-2"));
    say(&lab, &["new", "y"]);
    assert_eq!(lab.git(&["for-each-ref", "refs/agentree"]), "");
}

#[test]
fn a_free_checkout_that_was_deleted_by_hand_is_forgotten_even_if_its_commit_is_lost() {
    for head in [None, Some(""), Some("0123456789012345678901234567890123456789\n")] {
        let lab = shop();
        lab.checkout("x");
        say(&lab, &["rm", "x"]);
        lab.settle();
        if let Some(head) = head {
            std::fs::write(lab.main.join(".git/worktrees/shop-2/HEAD"), head).unwrap();
        }
        delete(&lab.root().join("shop-2"));
        say(&lab, &["new", "y"]);
        lab.settle();
        assert_eq!(lab.slots().len(), 1, "HEAD is {head:?}");
    }
}

#[test]
fn whoever_commits_or_stages_something_in_a_free_checkout_and_moves_it_can_go_on_there() {
    for (has_new_name, has_commit) in [(false, true), (true, true), (true, false)] {
        let lab = shop();
        let mut place = lab.checkout("x");
        let busy = keep_busy(&lab);
        say(&lab, &["rm", "x"]);
        if has_new_name {
            let _ = busy.unlock();
            say(&lab, &["tidy", lab.main.to_str().unwrap()]);
            lab.settle();
            place = lab.root().join("shop-2");
        }
        if has_commit {
            write(&place, &[("a.txt", "two\n")]);
            lab.commit_in(&place, "one more fix");
        }
        write(&place, &[("plan.md", "PLAN"), ("../far/away/notes.txt", "")]);
        lab.git_in(&place, &["add", "plan.md"]);
        let mine = lab.root().join("far/away/mine");
        rename(&place, &mine);
        let _ = busy.unlock();
        say(&lab, &["new", "y"]);
        lab.settle();
        let said = lab.agentree_in(&mine, &["adopt"]).err;
        assert!(said.contains("ready again, as it was left"), "{has_new_name}, {has_commit}, {said}");
        assert_eq!(lab.git_in(&mine, &["status", "--porcelain"]), "A  plan.md");
    }
}

#[test]
fn a_checkout_that_was_renamed_by_hand_stays_a_worktree() {
    let lab = shop();
    let top = lab.checkout("x");
    lab.git_in(&top, &["switch", "-q", "--detach"]);
    write(&top, &[("a.txt", "two\n")]);
    lab.commit_in(&top, "a commit without a branch");
    let own = lab.root().join("shop-login");
    rename(&top, &own);
    say(&lab, &["ls"]);
    say(&lab, &["new", "y"]);
    lab.settle();
    lab.git(&["worktree", "repair", own.to_str().unwrap()]);
    assert_eq!(unnamed(&lab), "", "nothing leads to this commit");
}

#[test]
fn a_commit_without_a_branch_stays_when_its_checkout_goes() {
    for (missing, args) in [("", &["rm", "--purge", "x"][..]), ("main", &["rm", "--purge", "x"]), ("x", &["rm", "x"])] {
        let mut lab = shop();
        let top = lab.checkout("x");
        lab.git_in(&top, &["switch", "-q", "--detach"]);
        write(&top, &[("a.txt", "two\n")]);
        lab.commit_in(&top, "a commit without a branch");
        lab.settle();
        let elsewhere = lab.root().join("far/away");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        if missing == "main" {
            rename(&lab.main, &elsewhere);
            lab.main = elsewhere;
        } else if missing == "x" {
            rename(&top, &elsewhere);
        }
        let said = say(&lab, args);
        assert!(said.contains("a commit without a branch, as "), "{missing} is missing: {said}");
        assert_eq!(said.contains("its directory was not there any more"), missing == "x", "{said}");
        assert_eq!(unnamed(&lab), "", "nothing leads to this commit, {missing} is missing");
    }
}

/// Only the log of the checkout leads to such a commit, and that is deleted with the checkout.
#[test]
fn a_commit_without_a_branch_stays_even_if_somebody_has_left_it() {
    for leave in [&["switch", "-q", "x"][..], &["reset", "-q", "--hard", "HEAD~1"]] {
        let lab = shop();
        let top = lab.checkout("x");
        lab.git_in(&top, &["switch", "-q", "--detach"]);
        lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "a first try"]);
        lab.git_in(&top, &["commit", "-q", "--allow-empty", "--amend", "-m", "work"]);
        lab.git_in(&top, leave);
        let said = say(&lab, &["rm", "x"]);
        assert!(said.contains("a commit without a branch, as "), "after {leave:?}: {said}");
        let kept = lab.git(&["for-each-ref", "--format=%(contents:subject)", "refs/agentree"]);
        assert_eq!(kept, "work", "after {leave:?}");
    }
}

#[test]
fn a_checkout_of_a_branch_without_commits_can_be_given_back() {
    for (has_work, option) in [(false, "--force"), (true, "--force"), (true, "--purge")] {
        let lab = shop();
        let top = lab.checkout("x");
        lab.git_in(&top, &["switch", "-q", "--orphan", "pages"]);
        if has_work {
            write(&top, &[("index.html", "PAGE")]);
        }
        lab.agentree(&["rm", option, "pages"]);
        lab.settle();
        let is_kept = has_work && option != "--purge";
        assert_eq!((top.exists(), lab.slots().len()), (is_kept, usize::from(is_kept)), "{has_work}, {option}");
        if is_kept {
            assert_eq!(lab.checkout("pages"), top);
            assert!(top.join("index.html").exists());
        }
    }
}

#[test]
fn a_branch_that_somebody_has_checked_out_elsewhere_is_not_deleted() {
    for command in [&["rm", "--purge", "shop-1"][..], &["rm", "x"]] {
        let lab = shop();
        let plan = lab.checkout("x").join("plan.md");
        write(&lab.root().join("shop-1"), &[("plan.md", "")]);
        say(&lab, &["rm", "x"]);
        lab.git(&["switch", "-q", "x"]);
        std::fs::remove_file(plan).unwrap();
        say(&lab, command);
        assert_eq!(lab.git(&["status", "--porcelain", "--branch"]), "## x", "after {command:?}");
    }
}

#[test]
fn a_branch_behind_an_alias_is_not_deleted() {
    let lab = shop();
    lab.checkout("master");
    lab.git(&["symbolic-ref", "refs/heads/master", "refs/heads/main"]);
    say(&lab, &["rm", "master"]);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "main");
}

// Uncommitted work

#[test]
fn adopt_does_not_delete_work_that_was_kept() {
    for fails in [false, true] {
        let lab = shop();
        let top = lab.checkout("x");
        write(&top, &[("a.txt", "two\n"), ("plan.md", "UNTRACKED PLAN")]);
        say(&lab, &["rm", "x"]);
        let index = lab.main.join(".git/worktrees/shop-1/index");
        let whole = std::fs::read(&index).unwrap();
        if fails {
            std::fs::write(&index, "damaged").unwrap();
        }
        let said = say(&lab, &["adopt", top.to_str().unwrap()]);
        assert_eq!(said.contains("x: ready"), !fails, "{said}");
        std::fs::write(&index, whole).unwrap();
        // Clears away what holds nothing of value.
        say(&lab, &["new", "y"]);
        lab.settle();
        assert!(top.join("plan.md").exists(), "plan.md is gone, adopt fails: {fails}");
    }
}

#[test]
fn work_on_a_volume_that_is_not_mounted_is_not_given_up() {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", "dir = \"../volume/trees\"\n")]);
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two\n"), ("plan.md", "PLAN")]);
    lab.git_in(&top, &["add", "plan.md"]);
    lab.settle();
    let [volume, away] = ["volume", "away"].map(|name| lab.root().join(name));
    // This is what agentree writes down if it is a volume.
    let mut slot = lab.slots().remove(0);
    slot["within"] = json!([volume.join("trees"), "1"]);
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    rename(&volume, &away);
    for args in [&["new", "x"][..], &["run", "x", "--", "git", "--version"], &["rm", "x"], &["rm", "--force", "x"]] {
        let said = say(&lab, args);
        assert!(said.contains("Is its volume not mounted"), "{args:?}: {said}");
    }
    // Makes a directory in the place of the volume.
    let said = say(&lab, &["new", "y"]);
    assert!(said.contains("cannot be seen from here; is its volume not mounted?"), "{said}");
    lab.settle();
    rename(&volume, &lab.root().join("mistake"));
    rename(&away, &volume);
    assert_eq!(lab.checkout("x"), top);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), " M a.txt\nA  plan.md");
}

#[test]
fn a_checkout_that_was_out_of_sight_is_not_given_up() {
    for comes_back in [false, true] {
        let lab = shop();
        let top = lab.checkout("x");
        write(&top, &[("plan.md", "PLAN")]);
        lab.settle();
        write(lab.root(), &[("far/notes.txt", "")]);
        let away = lab.root().join("far").join("away");
        rename(&top, &away);
        // This is when agentree notices.
        say(&lab, &["new", "y"]);
        assert_eq!(lab.git_in(&away, &["status", "--porcelain", "--branch"]), "## x\n?? plan.md");
        let place = if comes_back {
            rename(&away, &top);
            top
        } else {
            lab.git(&["worktree", "repair", away.to_str().unwrap()]);
            away
        };
        let found = lab.list().into_iter().find(|checkout| checkout["name"] == "x").unwrap();
        assert_eq!((&found["state"], found["path"].as_str()), (&"ready".into(), place.to_str()));
    }
}

#[test]
fn a_kept_checkout_that_was_adopted_has_its_branch_and_its_own_files() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("plan.md", ""), ("data/labels.csv", "TYPED IN BY HAND")]);
    say(&lab, &["rm", "x"]);
    say(&lab, &["adopt", top.to_str().unwrap()]);
    lab.commit_in(&top, "plan");
    assert!(say(&lab, &["rm", "x"]).starts_with("x: given back"));
    say(&lab, &["new", "y"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "TYPED IN BY HAND"));
}

#[test]
fn a_commit_stays_if_its_checkout_is_moved_away_before_it_gets_its_new_name() {
    for is_in_background in [false, true] {
        let lab = shop();
        let top = lab.checkout("x");
        let busy = keep_busy(&lab);
        say(&lab, &["rm", "x"]);
        write(&top, &[("a.txt", "two\n"), ("../far/away/notes.txt", "")]);
        lab.commit_in(&top, "one more fix");
        rename(&top, &lab.root().join("far/away/mine"));
        let _ = busy.unlock();
        if is_in_background {
            lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
        }
        say(&lab, &["new", "y"]);
        lab.settle();
        assert_eq!(unnamed(&lab), "", "nothing leads to this commit, in the background: {is_in_background}");
    }
}

#[test]
fn an_edit_is_work_even_if_the_main_checkout_has_the_same_text() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two\n")]);
    lab.commit_in(&top, "second");
    // Taken back by hand; and a script that can be run now.
    write(&top, &[("a.txt", "one\n")]);
    #[cfg(unix)]
    {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(top.join("run.sh"), mode).unwrap();
    }
    let before = lab.git_in(&top, &["status", "--porcelain"]);
    say(&lab, &["rm", "x"]);
    assert_eq!(lab.git_in(&lab.checkout("x"), &["status", "--porcelain"]), before);
}

#[test]
fn a_branch_that_git_cannot_check_out_spoils_only_one_checkout() {
    let lab = shop();
    lab.git(&["switch", "-q", "-c", "big"]);
    write(&lab.main, &[(".gitattributes", "*.bin filter=big\n"), ("a.txt", "two\n"), ("model.bin", "a pointer")]);
    lab.commit("a model");
    lab.git(&["switch", "-q", "main"]);
    // As if a server for large files did not answer.
    lab.git(&["config", "filter.big.smudge", "exit 1"]);
    lab.git(&["config", "filter.big.required", "true"]);
    let branches = ["x", "y"];
    branches.iter().for_each(|branch| drop(lab.checkout(branch)));
    branches.iter().for_each(|branch| drop(say(&lab, &["rm", branch])));
    lab.settle();
    say(&lab, &["new", "big"]);
    lab.settle();
    assert_eq!(lab.slots().iter().map(|slot| &slot["phase"]).collect::<Vec<_>>(), ["free"]);
}

#[test]
fn staged_changes_do_not_get_to_the_next_branch() {
    let lab = shop();
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    let place = lab.root().join("shop-2");
    write(&place, &[("plan.md", "of x\n")]);
    lab.git_in(&place, &["add", "plan.md"]);
    assert_eq!(lab.git_in(&lab.checkout("y"), &["status", "--porcelain"]), "");
}

#[test]
fn work_in_a_checkout_that_waits_for_its_new_name_stays_and_does_not_get_to_the_next_branch() {
    for file in ["notes.local", "plan.md"] {
        let lab = shop();
        let top = lab.checkout("x");
        let busy = keep_busy(&lab);
        say(&lab, &["rm", "x"]);
        write(&top, &[(file, "TYPED IN AFTERWARDS")]);
        lab.git_in(&top, &["add", "--all"]);
        let _ = busy.unlock();
        assert!(!lab.checkout("y").join(file).exists(), "{file}");
        lab.settle();
        assert!(is_anywhere(lab.root(), "TYPED IN AFTERWARDS"), "{file}");
    }
}

#[test]
fn work_that_was_done_after_a_checkout_was_given_back_is_not_passed_over_in_silence() {
    let works = [
        ("a.txt", "work from an earlier checkout of x is still in"),
        ("notes.local", "files from an earlier checkout of x are kept for 30 days in"),
    ];
    for (file, words) in works {
        for (branch, is_in_background) in [("x", false), ("x", true), ("y", false)] {
            let lab = shop();
            let top = lab.checkout("x");
            let busy = keep_busy(&lab);
            say(&lab, &["rm", "x"]);
            write(&top, &[(file, "TYPED IN AFTERWARDS")]);
            if is_in_background {
                let _ = busy.unlock();
                say(&lab, &["tidy", lab.main.to_str().unwrap()]);
                lab.settle();
            }
            let said = say(&lab, &["new", branch]);
            assert_eq!(said.matches(words).count(), 1, "{file}, in the background: {is_in_background}, {said}");
        }
    }
}

#[test]
fn whoever_has_gone_on_in_a_free_checkout_can_go_back_there() {
    let lab = shop();
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    let place = lab.root().join("shop-2");
    write(&place, &[("a.txt", "TYPED IN AFTERWARDS")]);
    let words = format!("work from an earlier checkout of x is still in {}", place.display());
    // The second one comes a month after the checkout was given back, but the work in it is not that old.
    for branch in ["y", "x"] {
        let said = say(&lab, &["new", branch]);
        assert!(said.contains(&words) && said.matches("note").count() == 1, "{said}");
        lab.settle();
        older(&lab.main, "shop-2", 31);
    }
    assert_eq!(lab.checkout("shop-2"), place);
}

/// The Finder writes there as well if somebody has a window open.
#[test]
fn what_the_system_leaves_in_a_free_checkout_is_no_work() {
    let lab = shop();
    lab.git(&["switch", "-q", "-c", "y"]);
    write(&lab.main, &[(".DS_Store", "committed by mistake")]);
    lab.commit("a file of the Finder");
    lab.git(&["switch", "-q", "main"]);
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    write(&lab.root().join("shop-2"), &[(".DS_Store", "")]);
    assert_eq!(read(lab.checkout("y").join(".DS_Store")), "committed by mistake");
    assert_eq!(lab.slots().len(), 1, "it is the same checkout");
}

/// As on Windows, where a directory gets no new name as long as a program has one of its files open.
#[cfg(unix)]
#[test]
fn files_that_were_set_aside_are_named_even_if_the_checkout_is_ready_only_after_another_attempt() {
    use std::os::unix::fs::PermissionsExt;
    let lab = shop();
    let top = lab.checkout("x");
    let set_mode = |mode| std::fs::set_permissions(lab.root(), std::fs::Permissions::from_mode(mode)).unwrap();
    let busy = keep_busy(&lab);
    say(&lab, &["rm", "x"]);
    write(&top, &[("notes.local", "TYPED IN AFTERWARDS")]);
    set_mode(0o555);
    let _ = busy.unlock();
    say(&lab, &["tidy", lab.main.to_str().unwrap()]);
    // If another process was at it already, ours has ended at once.
    let _ = keep_busy(&lab).unlock();
    set_mode(0o755);
    let said = say(&lab, &["new", "y"]);
    assert!(said.contains("files from an earlier checkout of x are kept for 30 days in"), "{said}");
}

/// Whoever has used a checkout may go on there for a moment.
#[cfg(unix)]
#[test]
fn what_is_written_while_a_released_checkout_is_examined_is_set_aside() {
    let lab = shop();
    write(&lab.main, &[(".env", "")]);
    lab.checkout("x");
    // Git is asked about the files that it does not track as soon as they are listed. Somebody writes one more each time.
    let program = "case $* in *check-ignore*) [ ! -e ../shop-1 ] || echo \"WORK $$\" | tee -a ../written >../shop-1/$$.local;; \
                   esac\nPATH=${PATH#*:}\nexec git \"$@\"";
    common::write_program(&lab.root().join("bin"), "git", program, "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    command.args(["rm", "x"]).env("PATH", common::path_with(&lab.root().join("bin")));
    assert_eq!(common::say(&mut command).code, 0);
    lab.settle();
    let (written, kept) = (read(lab.root().join("written")), lab.main.join(".git/agentree/kept"));
    let mut lost: Vec<&str> = written.lines().filter(|text| !is_anywhere(&kept, text)).collect();
    // The last one came when the look for such files had begun.
    assert_eq!(lost.pop(), written.lines().last());
    assert!(lost.is_empty() && written.lines().count() > 1, "{lost:?} of {written}");
}

/// It goes if somebody has worked in its repository, and to delete it takes a while.
#[cfg(unix)]
#[test]
fn what_is_written_while_a_submodule_is_deleted_is_not_lost() {
    let names: Vec<String> = (0..300).map(|n| format!("{n}.c")).collect();
    let (_library, lab) = Lab::with_submodule(&names.iter().map(|name| (&**name, "")).collect::<Vec<_>>());
    write(&lab.main, &[(".gitignore", "*.local\n")]);
    lab.commit("rules");
    let top = lab.checkout("x");
    lab.git_in(&top.join("lib"), &["branch", "idea"]);
    let writer = std::thread::spawn(move || {
        let count = || std::fs::read_dir(top.join("lib")).map_or(0, Iterator::count);
        let (all, start) = (count(), std::time::Instant::now());
        while count() == all && start.elapsed().as_secs() < 20 {}
        std::fs::write(top.join("notes.local"), "WRITTEN LATE")
    });
    say(&lab, &["rm", "x"]);
    lab.settle();
    lab.checkout("y");
    lab.settle();
    // Whoever gets an error knows that nothing was written.
    assert!(writer.join().unwrap().is_err() || is_anywhere(lab.root(), "WRITTEN LATE"));
}

#[test]
fn whoever_goes_on_where_files_were_set_aside_is_told_where_they_are_unless_somebody_has_fetched_them() {
    // Alone, so that only empty directories are left, or together with these.
    let ways = [(None, "adopt"), (Some("shop-1/data/in/rows.csv"), "adopt"), (Some("shop-1"), "new")];
    for (fetched, command) in ways {
        let lab = shop();
        write(&lab.main, &[("agentree.toml", "reuse-paths = true\n")]);
        lab.commit("settings");
        let top = lab.checkout("x");
        let busy = keep_busy(&lab);
        say(&lab, &["rm", "x"]);
        write(&top, &[("data/in/rows.csv", "TYPED IN AFTERWARDS")]);
        let _ = busy.unlock();
        say(&lab, &["tidy", lab.main.to_str().unwrap()]);
        lab.settle();
        if let Some(name) = fetched {
            rename(&lab.main.join(".git/agentree/kept").join(name), &lab.root().join("fetched"));
        }
        let said = match command {
            "adopt" => lab.agentree_in(&top, &["adopt"]).err,
            _ => say(&lab, &["new", "y"]),
        };
        let is_told = said.contains("files from an earlier checkout of x are kept for 30 days in");
        assert_eq!(is_told, fetched.is_none(), "{command}, {fetched:?}, {said}");
    }
}

#[test]
fn work_is_not_said_to_be_that_of_a_branch_that_had_the_checkout_before() {
    for is_taken_back in [false, true] {
        let lab = shop();
        lab.checkout("x");
        say(&lab, &["rm", "x"]);
        lab.settle();
        let place = lab.root().join("shop-2");
        if is_taken_back {
            // Somebody goes on there, as agentree advises.
            write(&place, &[("a.txt", "TYPED IN AFTERWARDS")]);
            say(&lab, &["new", "z"]);
            lab.checkout("shop-2");
            lab.git_in(&place, &["switch", "-q", "-c", "y"]);
        }
        assert_eq!(lab.checkout("y"), place);
        write(&place, &[("a.txt", "WORK OF Y")]);
        say(&lab, &["rm", "y"]);
        let said = say(&lab, &["new", "x"]);
        assert!(!said.contains("note"), "{is_taken_back}, {said}");
    }
}

#[test]
fn a_free_checkout_is_not_said_to_have_work_in_it_because_it_was_moved() {
    let lab = shop();
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    rename(&lab.root().join("shop-2"), &lab.root().join("backup"));
    let said = say(&lab, &["new", "x"]);
    assert!(!said.contains("note"), "{said}");
}

#[test]
fn two_weeks_do_not_delete_work_in_a_checkout_that_was_given_back() {
    let lab = shop();
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    write(&lab.root().join("shop-2"), &[("a.txt", "EDITED LATER"), ("plan.md", "PLAN")]);
    older(&lab.main, "shop-2", 15);
    say(&lab, &["new", "--fresh", "y"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "EDITED LATER"));
}

#[test]
fn work_of_yesterday_is_not_deleted_with_what_was_kept_a_month_ago() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two\n")]);
    say(&lab, &["rm", "x"]);
    write(&top, &[("plan.md", "PLAN OF YESTERDAY")]);
    older(&lab.main, "shop-1", 31);
    say(&lab, &["new", "y"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "PLAN OF YESTERDAY"));
}

/// Whatever changes there is a sign that somebody needs it. So if we changed anything, it would never be deleted.
#[test]
fn nothing_in_a_kept_checkout_changes_when_agentree_looks_whether_somebody_needs_it() {
    let (_library, lab) = with_submodule();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "two\n")]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    let entry = lab.main.join(".git/worktrees/shop-1");
    let dirs = [top.join("lib"), entry.join("modules/lib"), top, entry];
    let times = || {
        let paths = dirs.iter().flat_map(|dir| names_in(dir).into_iter().map(|name| dir.join(name)));
        paths.map(|path| (path.metadata().unwrap().modified().unwrap(), path)).collect::<Vec<_>>()
    };
    let before = times();
    wait();
    older(&lab.main, "shop-1", 31);
    say(&lab, &["new", "y"]);
    lab.settle();
    let changed: Vec<_> = times().into_iter().filter(|file| !before.contains(file)).collect();
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn a_checkout_that_was_deleted_by_hand_is_not_mentioned_after_its_time() {
    let lab = shop();
    delete(&lab.checkout("x"));
    // From then on it is missed.
    lab.checkout("y");
    older(&lab.main, "shop-1", 31);
    // To ask for its branch does not make it any younger.
    for _ in 0..2 {
        let said = say(&lab, &["new", "x"]);
        assert!(!said.contains("is missing"), "{said}");
        say(&lab, &["rm", "x"]);
        lab.settle();
    }
}

#[test]
fn work_that_is_done_after_a_failed_release_stays() {
    for has_work in [false, true] {
        let lab = shop();
        let top = lab.checkout("x");
        write(&top, &[("notes.local", "MADE BEFORE")]);
        if has_work {
            write(&top, &[("a.txt", "two\n")]);
        }
        // Git cannot take the branch out of the checkout.
        let log = lab.main.join(".git/worktrees/shop-1/logs/HEAD");
        std::fs::remove_file(&log).unwrap();
        write(&log, &[("in-the-way", "")]);
        assert_eq!(lab.agentree_in(&lab.main, &["rm", "x"]).code, 1);
        std::fs::remove_dir_all(log).unwrap();
        write(&top, &[("plan.md", "MADE AFTERWARDS")]);
        say(&lab, &["new", "y"]);
        lab.settle();
        assert_eq!(lab.list().iter().find(|checkout| checkout["name"] == "x").unwrap()["state"], "kept");
        assert_eq!(lab.checkout("x"), top);
        assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "x");
        assert_eq!(read(top.join("plan.md")), "MADE AFTERWARDS");
        assert_eq!(read(top.join("notes.local")), "MADE BEFORE");
    }
}

/// Files can be taken out of the first directory but not put into it, and the second one cannot be moved.
#[cfg(target_os = "macos")]
#[test]
fn whoever_goes_back_after_a_failed_release_is_told_where_files_are_that_could_not_go_back() {
    let lab = shop();
    write(&lab.main, &[("data/labels", "")]);
    let top = lab.checkout("x");
    wait();
    write(&top, &[("data/orders", "ORDERS"), ("notes/plan", "PLAN")]);
    let protect = |dir: &str, rule: &str| {
        let done = std::process::Command::new("chmod").args(["+a", rule]).arg(top.join(dir)).status();
        assert!(done.unwrap().success());
    };
    protect("data", "everyone deny add_file");
    protect("notes", "everyone deny delete,delete_child");
    assert!(say(&lab, &["rm", "x"]).contains("some of its files are in"));
    let said = say(&lab, &["new", "x"]);
    assert!(said.contains("some are kept for") && is_anywhere(&lab.main.join(".git"), "ORDERS"), "{said}");
}

/// For example because a file belongs to another user.
#[cfg(unix)]
#[test]
fn a_checkout_that_cannot_be_given_back_keeps_its_branch() {
    let lab = shop();
    let top = lab.checkout("x");
    // There is nothing to keep, because the main checkout has the same.
    [&lab.main, &top].into_iter().for_each(|dir| write(dir, &[("a.txt", "two\n")]));
    let fails = r#"case $* in *checkout-index*) exit 1;; esac; PATH=$REAL_PATH; exec git "$@""#;
    let said = with_git(&lab, fails, &["rm", "x"]);
    assert_eq!((said.code, lab.git_in(&top, &["branch", "--show-current"])), (1, "x".into()), "{}", said.err);
}

/// Somebody may work in a checkout while its packages are installed. What a command makes at that time looks the same.
#[test]
fn what_appears_before_a_checkout_is_ready_is_set_aside() {
    let setup = "setup = [\"git config --file notes.local --add my.plan x\"]\n";
    let lab = Lab::new(&[FILES[0], ("agentree.toml", setup)]);
    lab.checkout("x");
    let said = say(&lab, &["rm", "x"]);
    assert!(said.contains("notes.local for 30 days in "), "{said}");
}

#[test]
fn a_file_whose_name_is_written_differently_on_disk_is_in_every_checkout() {
    let lab = Lab::new(&[("Readme.md", "hello\n"), ("a.txt", "")]);
    std::fs::rename(lab.main.join("Readme.md"), lab.main.join("README.md")).unwrap();
    // Where names are the same if they differ only in case, git does not see a difference.
    if lab.git(&["status", "--porcelain"]).is_empty() {
        assert_eq!(lab.git_in(&lab.checkout("x"), &["status", "--porcelain"]), "");
    }
}

// Which checkout is meant

#[test]
fn purge_deletes_the_checkout_that_the_message_was_about() {
    let lab = shop();
    write(&lab.checkout("x"), &[("old.md", "OLD WORK")]);
    let message = say(&lab, &["rm", "x"]);
    // The branch goes on in the main checkout.
    lab.git(&["switch", "-q", "x"]);
    write(&lab.main, &[("a.txt", "two\n")]);
    lab.commit("second");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.checkout("x"), &[("new.md", "NEW WORK")]);
    // The name alone is not enough, now that there are two.
    assert!(say(&lab, &["rm", "--purge", "x"]).contains("several checkouts"));
    say(&lab, &["rm", "--purge", advice(&message, "agentree rm --purge ")]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "NEW WORK") && !is_anywhere(lab.root(), "OLD WORK"));
}

#[test]
fn purge_does_not_delete_another_worktree() {
    let lab = Lab::new(&[(".gitignore", ".claude/worktrees/\n"), ("a.txt", "")]);
    let top = lab.checkout("x");
    let other = top.join(".claude/worktrees/other");
    lab.git_in(&top, &["worktree", "add", "-q", ".claude/worktrees/other"]);
    write(&other, &[("idea.md", "WORK ON ANOTHER BRANCH")]);
    for args in [&["rm", "--purge", "x"][..], &["rm", "--purge", "--force", "x"]] {
        let said = say(&lab, args);
        assert!(["git worktree move ", "git worktree remove "].iter().all(|way| said.contains(way)), "{said}");
    }
    assert_eq!(read(other.join("idea.md")), "WORK ON ANOTHER BRANCH");
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "x");
    // Git still has an entry for it.
    delete(&other);
    lab.agentree(&["rm", "--purge", "x"]);
}

#[test]
fn a_name_without_a_checkout_does_not_stand_for_the_current_one() {
    let lab = Lab::new(&[("docs/a.md", ""), ("a.txt", "")]);
    lab.checkout("docs");
    let top = lab.checkout("page");
    write(&top, &[("page.js", "WORK ON PAGE")]);
    lab.agentree_in(&top, &["rm", "docs"]);
    lab.agentree_in(&top, &["rm", "--purge", "docs"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "WORK ON PAGE"));
}

#[test]
fn the_printed_command_brings_the_work_back_after_a_branch_was_renamed() {
    let lab = shop();
    let top = lab.checkout("task-1");
    lab.git_in(&top, &["branch", "-m", "task-1", "fix-login"]);
    write(&top, &[("a.txt", "two\n")]);
    lab.commit_in(&top, "first part");
    write(&top, &[("plan.md", "")]);
    let said = say(&lab, &["rm", "fix-login"]);
    assert!(lab.checkout(advice(&said, "to go on: agentree new ")).join("plan.md").exists());
}

#[test]
fn the_printed_command_brings_the_latest_work_back() {
    let lab = shop();
    write(&lab.checkout("x"), &[("one.md", "")]);
    say(&lab, &["rm", "x"]);
    lab.git(&["switch", "-q", "x"]);
    write(&lab.main, &[("a.txt", "two\n")]);
    lab.commit("second");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.checkout("x"), &[("two.md", "")]);
    let said = say(&lab, &["rm", "x"]);
    assert!(lab.checkout(advice(&said, "to go on: agentree new ")).join("two.md").exists());
}

#[test]
fn the_printed_command_brings_work_on_a_commit_back() {
    for kind in ["tag", "branch"] {
        let lab = shop();
        lab.git(&[kind, "v1.0"]);
        let top = lab.agentree(&["new", "--detach", "v1.0"]).out;
        write(Path::new(top.trim_end()), &[("analysis.md", "")]);
        let said = say(&lab, &["rm", "v1.0"]);
        assert!(lab.checkout(advice(&said, "to go on: agentree new ")).join("analysis.md").exists(), "{kind}");
    }
}

#[test]
fn the_printed_command_brings_the_work_back_after_the_main_checkout_was_renamed() {
    let lab = shop();
    write(&lab.checkout("x"), &[("a.txt", "two\n")]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    let main = lab.root().join("webshop");
    std::fs::rename(&lab.main, &main).unwrap();
    let said = lab.agentree_in(&main, &["new", "x"]);
    assert_eq!(read(Path::new(said.out.trim_end()).join("a.txt")), "two\n", "{}", said.err);
}

#[test]
fn work_is_found_under_the_branch_on_which_it_was_done() {
    let lab = shop();
    let top = lab.checkout("x");
    lab.git_in(&top, &["switch", "-q", "-c", "fix-login"]);
    write(&top, &[("a.txt", "the fix\n")]);
    say(&lab, &["rm", "fix-login"]);
    assert_eq!(read(lab.checkout("fix-login").join("a.txt")), "the fix\n");
}

// Files that git ignores

#[test]
fn files_that_were_moved_in_with_their_directory_are_set_aside() {
    let lab = shop();
    write(&lab.main, &[("data/seed/1.csv", "1\n")]);
    let downloads = lab.root().join("Downloads");
    write(&downloads, &[("photos/1.jpg", "PHOTO"), ("seed/1.csv", "BETTER SEED")]);
    wait();
    let data = lab.checkout("x").join("data");
    std::fs::rename(data.join("seed"), lab.root().join("replaced")).unwrap();
    for name in ["photos", "seed"] {
        std::fs::rename(downloads.join(name), data.join(name)).unwrap();
    }
    say(&lab, &["rm", "x"]);
    say(&lab, &["new", "y"]);
    lab.settle();
    let lost: Vec<_> = ["PHOTO", "BETTER SEED"].into_iter().filter(|text| !is_anywhere(lab.root(), text)).collect();
    assert!(lost.is_empty(), "lost: {lost:?}");
}

/// Although every directory above them has a new entry, as if somebody had moved them here.
#[test]
fn copies_are_not_set_aside_because_the_main_checkout_has_changed_since() {
    for is_used in [false, true] {
        let lab = shop();
        write(&lab.main, &[("web/a.js", ""), ("web/data/in/a", "1"), ("web/data/in/b", "1"), ("web/notes.local", "1")]);
        lab.commit("web");
        if is_used {
            lab.checkout("w");
            say(&lab, &["rm", "w"]);
            lab.settle();
        }
        let top = lab.checkout("x");
        write(&top, &[("web/b.js", ""), ("plan.md", ""), ("web/data/own", ""), ("web/data/in/own", "")]);
        lab.commit_in(&top, "work");
        write(&lab.main, &[("web/notes.local", "2"), ("web/data/in/a", "2")]);
        std::fs::remove_file(lab.main.join("web/data/in/b")).unwrap();
        say(&lab, &["rm", "x"]);
        let place = lab.main.join(".git/agentree/kept").join(top.file_name().unwrap());
        let kept =
            [names_in(&place.join("web")), names_in(&place.join("web/data")), names_in(&place.join("web/data/in"))];
        assert_eq!(kept, [&["data"][..], &["in", "own"], &["own"]], "used before: {is_used}");
    }
}

#[test]
fn a_directory_that_was_moved_into_a_free_checkout_is_set_aside() {
    let lab = shop();
    write(&lab.main, &[("data/1.csv", "1\n")]);
    lab.checkout("x");
    // Older than the end of the preparation that follows, but not written by it.
    write(lab.root(), &[("Downloads/1.csv", "BETTER DATA")]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    let data = lab.root().join("shop-2/data");
    std::fs::rename(&data, lab.root().join("replaced")).unwrap();
    std::fs::rename(lab.root().join("Downloads"), data).unwrap();
    say(&lab, &["new", "y"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "BETTER DATA"));
}

#[test]
fn settings_that_were_adapted_to_a_checkout_are_not_set_aside() {
    let package = r#"{"scripts": {"dev": "vite --port 3000"}}"#;
    let lab = Lab::new(&[(".gitignore", ".env\n*.local\n"), ("web/package.json", package)]);
    write(&lab.main, &[("web/.env", "PORT=3000\n")]);
    let web = lab.checkout("x").join("web");
    assert_ne!(read(web.join(".env")), "PORT=3000\n");
    wait();
    write(&web, &[("notes.local", "")]);
    say(&lab, &["rm", "x"]);
    assert_eq!(names_in(&lab.main.join(".git/agentree/kept/shop-1/web")), ["notes.local"]);
}

/// To another volume every file is copied, which can take minutes.
#[test]
fn files_come_back_if_agentree_was_interrupted_while_it_set_them_aside() {
    let lab = shop();
    let (top, kept) = (lab.checkout("x"), lab.main.join(".git/agentree/kept"));
    wait();
    write(&top, &[("data/orders", "ORDERS"), (".env", "KEY=mine\n")]);
    // All copies are there, and the first of the originals is gone.
    let interrupt = || {
        let description = r#"{"name": "x", "files": [".env", "data/orders"]}"#;
        let copies = [("shop-1/.env", "KEY=mine\n"), ("shop-1/data/orders", "ORDERS"), ("shop-1/.agentree-part-1", "")];
        write(&kept, &[("shop-1.json", description)]);
        write(&kept, &copies);
        std::fs::remove_file(top.join("data/orders")).unwrap();
        describe(&lab.main, "shop-1", |slot| slot["aside"] = "shop-1".into());
    };
    interrupt();
    say(&lab, &["new", "x"]);
    assert_eq!((read(top.join("data/orders")), names_in(&kept).len()), ("ORDERS".into(), 0));

    // Somebody has gone on there, and has another file in the same place.
    interrupt();
    write(&top, &[("data/orders", "NEW ORDERS")]);
    assert!(say(&lab, &["new", "x"]).contains("some are kept for 30 days in"));
    assert_eq!([top.join("data/orders"), kept.join("shop-1/data/orders")].map(read), ["NEW ORDERS", "ORDERS"]);
    std::fs::remove_dir_all(kept.join("shop-1")).unwrap();

    interrupt();
    say(&lab, &["rm", "x"]);
    assert_eq!(names_in(&kept), ["shop-1", "shop-1.json"]);
    assert_eq!([".env", "data/orders"].map(|name| read(kept.join("shop-1").join(name))), ["KEY=mine\n", "ORDERS"]);
}

#[test]
fn edits_in_a_directory_that_the_main_checkout_has_lost_are_set_aside() {
    let lab = shop();
    write(&lab.main, &[("data/labels.csv", "1\n")]);
    wait();
    let top = lab.checkout("x");
    write(&top, &[("data/labels.csv", "TYPED IN BY HAND")]);
    std::fs::rename(lab.main.join("data"), lab.root().join("data-of-last-year")).unwrap();
    say(&lab, &["rm", "x"]);
    say(&lab, &["new", "y"]);
    lab.settle();
    assert!(is_anywhere(lab.root(), "TYPED IN BY HAND"));
}

/// Only a path of a special kind leads to it on Windows. Git Bash and WSL make such directories, too.
#[test]
fn a_directory_whose_name_ends_with_a_dot_is_copied_set_aside_and_deleted_like_any_other() {
    let lab = shop();
    let place = |top: &Path| {
        let start = if cfg!(windows) { r"\\?\" } else { "" };
        PathBuf::from(format!("{start}{}", top.join("data").join("Acme Inc.").display()))
    };
    std::fs::create_dir_all(place(&lab.main)).unwrap();
    std::fs::write(place(&lab.main).join("logo"), "LOGO").unwrap();
    wait();
    let top = lab.checkout("x");
    assert_eq!(read(place(&top).join("logo")), "LOGO");
    std::fs::write(place(&top).join("contract"), "CONTRACT").unwrap();
    say(&lab, &["rm", "x"]);
    assert_eq!(names_in(&place(&lab.main.join(".git").join("agentree").join("kept").join("shop-1"))), ["contract"]);
    lab.checkout("y");
    lab.agentree(&["rm", "--purge", "y"]);
    lab.settle();
}

#[test]
fn files_in_directories_with_a_common_name_are_set_aside() {
    let lab = shop();
    write(&lab.main, &[("storage/public/logo.png", "logo"), ("storage/private/key", "key"), ("data/raw/a.csv", "1")]);
    wait();
    let made = [
        ("storage/private/contract.pdf", "CONTRACT"),
        ("storage/public/avatar.png", "AVATAR"),
        ("data/target/labels.csv", "LABELS"),
        ("tmp/plan.md", "PLAN IN TMP"),
    ];
    write(&lab.checkout("x"), &made);
    say(&lab, &["rm", "x"]);
    say(&lab, &["new", "y"]);
    lab.settle();
    let lost: Vec<_> = made.iter().filter(|(_, text)| !is_anywhere(lab.root(), text)).map(|(path, _)| path).collect();
    assert!(lost.is_empty(), "lost: {lost:?}");
}

/// People let servers keep their data beside the environments of direnv, which calls its directory a cache, and Netlify's
/// program has a database beside what it compiles. Tables, models and scripts can have the names of generated code.
#[test]
fn data_that_looks_like_something_that_tools_can_make_again_is_set_aside() {
    for has_main in [false, true] {
        let ignored = ".direnv\n.netlify\ngenerated\n*.pb\n*_gen.py\n";
        let lab = Lab::new(&[(".gitignore", ignored), ("data/README.md", "")]);
        let of_tools = [(".direnv/CACHEDIR.TAG", ""), (".netlify/functions/a.js", ""), ("data/generated/a.py", "")];
        if has_main {
            write(&lab.main, &of_tools);
        }
        wait();
        let made = [
            (".direnv/postgres/base/1", "ROWS"),
            (".netlify/db/base/1", "TABLES"),
            ("data/generated/labels.csv", "LABELS"),
            ("data/model.pb", "MODEL"),
            ("data/orders_gen.py", "SCRIPT"),
        ];
        let top = lab.checkout("x");
        write(&top, &of_tools);
        write(&top, &made);
        say(&lab, &["rm", "x"]);
        say(&lab, &["new", "y"]);
        lab.settle();
        let lost: Vec<_> =
            made.iter().filter(|(_, text)| !is_anywhere(lab.root(), text)).map(|(path, _)| path).collect();
        assert!(lost.is_empty(), "lost: {lost:?}, the main checkout has such directories: {has_main}");
    }
}

/// Pixi keeps them beside its environments.
#[test]
fn settings_in_a_directory_with_packages_are_set_aside_and_do_not_get_to_the_next_branch() {
    let lab = Lab::new(&[(".gitignore", ".pixi\n")]);
    let settings = |top: &Path| format!("default-channels = ['file://{}/channel']\n", top.display());
    write(&lab.main, &[(".pixi/config.toml", &settings(&lab.main)), (".pixi/envs/default/conda-meta/history", "")]);
    wait();
    write(&lab.checkout("x"), &[(".pixi/config.toml", "TYPED IN BY HAND")]);
    say(&lab, &["rm", "x"]);
    let top = lab.checkout("y");
    assert_eq!(read(top.join(".pixi/config.toml")), settings(&top));
    assert!(is_anywhere(lab.root(), "TYPED IN BY HAND"));
}

#[test]
fn a_clone_in_an_ignored_directory_is_set_aside_as_a_whole() {
    let lab = shop();
    let other = lab.main.join("external/lib");
    write(&other, &[("lib.txt", "1\n")]);
    lab.git_in(&other, &["init", "-q", "-b", "main"]);
    lab.commit_in(&other, "first");
    wait();
    let top = lab.checkout("x").join("external/lib");
    lab.git_in(&top, &["switch", "-q", "-c", "build/windows"]);
    write(&top, &[("lib.txt", "2\n")]);
    lab.commit_in(&top, "work in the other repository");
    say(&lab, &["rm", "x"]);
    let kept = lab.main.join(".git/agentree/kept/shop-1/external/lib");
    assert!(lab.git_in(&kept, &["log", "--oneline", "build/windows"]).contains("work in the other repository"));
}

/// Somebody writes what is there, although elsewhere such a directory next to a `package.json` comes from a build.
#[test]
fn work_in_the_library_of_a_clone_is_set_aside() {
    let lab = Lab::new(&[(".gitignore", "external/\ndeps/\n"), ("mix.exs", "")]);
    // Mix has its packages in the second one.
    let places = ["external/ui", "deps/ui"];
    for clone in places.map(|place| lab.main.join(place)) {
        write(&clone, &[("package.json", "{}"), ("lib/index.js", "1\n")]);
        lab.git_in(&clone, &["init", "-q"]);
        lab.commit_in(&clone, "first");
    }
    wait();
    for file in ["lib/index.js", "lib/new.js"] {
        let files = places.map(|place| format!("{place}/{file}"));
        write(&lab.checkout("x"), &files.each_ref().map(|file| (&**file, &**file)));
        say(&lab, &["rm", "x"]);
        let is_kept = |file: &String| is_anywhere(&lab.main.join(".git/agentree/kept"), file);
        assert!(files.iter().all(is_kept), "{files:?}");
    }
}

/// On Windows, checkouts get no copies of Python environments, because these only work where they were made.
#[cfg(unix)]
#[test]
fn a_commit_in_a_clone_among_packages_is_set_aside_and_the_next_branch_gets_all_packages() {
    let settings = "reuse-paths = true\n";
    let lab = Lab::new(&[(".gitignore", ".venv/\n"), ("requirements.txt", ""), ("agentree.toml", settings)]);
    lab.git(&["clone", "-q", ".", ".venv/src/lib"]);
    write(&lab.main, &[(".venv/pyvenv.cfg", ""), (".venv/src/other/setup.py", "")]);
    wait();
    let top = lab.checkout("a");
    let clone = top.join(".venv/src/lib");
    write(&clone, &[("setup.py", "")]);
    lab.commit_in(&clone, "an idea");
    say(&lab, &["rm", "a"]);
    let kept = lab.main.join(".git/agentree/kept/shop-1/.venv/src");
    assert_eq!(lab.git_in(&kept.join("lib"), &["log", "-1", "--format=%s"]), "an idea");
    assert!(!kept.join("other").exists());
    lab.settle();
    assert_eq!(lab.checkout("b"), top);
    assert_eq!(lab.git_in(&clone, &["rev-parse", "HEAD"]), lab.git(&["rev-parse", "HEAD"]));
}

/// Mix does not notice any of this.
#[test]
fn whatever_happens_to_a_package_the_next_branch_gets_it() {
    let settings = ("agentree.toml", "reuse-paths = true\n");
    let lab = Lab::new(&[(".gitignore", "deps/\n"), ("mix.exs", ""), ("mix.lock", "%{}\n"), settings]);
    lab.git(&["config", "filter.picky.smudge", "case $PWD in */shop-1) exit 1;; esac; cat"]);
    lab.git(&["config", "filter.picky.clean", "cat"]);
    lab.git(&["config", "filter.picky.required", "true"]);
    lab.git(&["switch", "-q", "-c", "refused"]);
    write(&lab.main, &[(".gitattributes", "b.txt filter=picky\n"), ("b.txt", "")]);
    lab.commit("a file");
    lab.git(&["switch", "-q", "main"]);
    let (clone, file) = (lab.main.join("deps/live"), "deps/live/mix.exs");
    write(&lab.main, &[(file, "1\n"), ("deps/other/mix.exs", "")]);
    lab.git_in(&clone, &["init", "-q"]);
    lab.commit_in(&clone, "first");
    wait();
    let top = lab.checkout("a");
    let edit = || write(&top, &[(file, "2\n")]);
    let give_back = |branch: &str| {
        say(&lab, &["rm", branch]);
        lab.settle();
    };
    let is_whole =
        |branch: &str| lab.checkout(branch) == top && std::fs::read(top.join(file)).is_ok_and(|text| text == b"1\n");
    edit();
    give_back("a");
    assert!(is_whole("b"), "after an edit");
    std::fs::remove_dir_all(top.join("deps/live")).unwrap();
    give_back("b");
    assert!(is_whole("c"), "after it was deleted");
    give_back("c");
    edit();
    assert!(is_whole("d"), "after an edit while the checkout belonged to nobody");
    give_back("d");
    edit();
    let said = say(&lab, &["new", "refused"]);
    assert!(said.contains("a used checkout could not be prepared"), "{said}");
    // Git may have left a file there. Then this is a new checkout.
    assert_eq!(read(lab.checkout("e").join(file)), "1\n", "after that and a branch that git could not check out");
}

#[test]
fn files_of_one_branch_do_not_replace_those_of_another() {
    let lab = Lab::new(&[(".gitignore", "*.local\n"), ("agentree.toml", "reuse-paths = true\n")]);
    write(&lab.checkout("a"), &[("notes.local", "NOTES OF A")]);
    say(&lab, &["rm", "a"]);
    lab.settle();
    write(&lab.checkout("b"), &[("notes.local", "NOTES OF B")]);
    say(&lab, &["rm", "b"]);
    assert!(is_anywhere(lab.root(), "NOTES OF A"));
}

/// `cp -p`, `rsync -t` and some archives give files such times.
#[test]
fn a_file_is_not_taken_for_a_copy_because_it_has_the_size_and_the_time_of_the_original() {
    let lab = shop();
    write(&lab.main, &[("theme.local", "theme=dark")]);
    let top = lab.checkout("x");
    write(&top, &[("theme.local", "theme=BLUE")]);
    let time = std::fs::metadata(lab.main.join("theme.local")).unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(top.join("theme.local")).unwrap().set_modified(time).unwrap();
    say(&lab, &["rm", "x"]);
    assert_eq!(read(lab.checkout("y").join("theme.local")), "theme=dark");
    assert!(is_anywhere(lab.root(), "theme=BLUE"));
}

#[test]
fn a_commit_in_a_checkout_that_a_branch_could_not_use_survives() {
    let lab = shop();
    // Git cannot write one of its files in the used checkout.
    lab.git(&["config", "filter.picky.smudge", "case $PWD in */shop-2) exit 1;; esac; cat"]);
    lab.git(&["config", "filter.picky.clean", "cat"]);
    lab.git(&["config", "filter.picky.required", "true"]);
    write(&lab.main, &[(".gitattributes", "b.txt filter=picky\n")]);
    lab.commit("rules");
    lab.git(&["switch", "-q", "-c", "other"]);
    // Only one file, because it depends on the system in which order git writes several.
    write(&lab.main, &[("b.txt", "")]);
    lab.commit("a file");
    lab.git(&["switch", "-q", "main"]);
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    let said = say(&lab, &["new", "other"]);
    assert!(said.contains("a used checkout could not be prepared"), "{said}");
    lab.git_in(&lab.root().join("shop-2"), &["commit", "-q", "--allow-empty", "-m", "an idea"]);
    say(&lab, &["new", "y"]);
    lab.settle();
    let commits = lab.git(&["log", "--all", "--format=%s"]);
    assert!(commits.contains("an idea"), "{commits}");
}

#[test]
fn a_branch_may_have_a_file_that_others_ignore() {
    let lab = shop();
    lab.git(&["switch", "-q", "-c", "old"]);
    write(&lab.main, &[(".env", "of the branch")]);
    lab.git(&["add", "-f", ".env"]);
    lab.commit("settings");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[(".env", "of the main checkout")]);
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    assert_eq!(read(lab.checkout("old").join(".env")), "of the branch");
    assert_eq!(lab.slots().len(), 1);
}

#[test]
fn asking_again_does_not_delete_an_environment_made_by_hand() {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", "setup = \"exit 1\"\n")]);
    say(&lab, &["new", "x"]);
    write(&lab.root().join("shop-1"), &[(".venv/pyvenv.cfg", ""), (".venv/src/lib/patch.py", "NOT PUSHED")]);
    say(&lab, &["new", "x"]);
    assert!(is_anywhere(lab.root(), "NOT PUSHED"));
}

#[test]
#[cfg(unix)]
fn a_checkout_with_a_read_only_directory_can_be_given_back() {
    let lab = shop();
    // As Go stores modules.
    let install = |top: &Path, name: &str| {
        let place = top.join(".go/pkg/mod").join(name);
        write(&place, &[("lib.go", "package lib\n")]);
        std::fs::set_permissions(&place, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    };
    install(&lab.main, "one@v1");
    wait();
    let top = lab.checkout("x");
    install(&top, "two@v2");
    write(&top, &[(".env", "KEY=typed-in\n")]);
    say(&lab, &["rm", "x"]);
    let slot = lab.slots().into_iter().find(|slot| slot["id"] == "shop-1");
    assert!(slot.is_none_or(|slot| slot["phase"] != "ready"), "it still belongs to x");
}

// Things of other people

#[test]
fn a_shared_directory_behind_a_link_is_not_deleted() {
    let lab = Lab::new(&[(".gitignore", "data\n"), ("agentree.toml", "[files]\nshare = [\"data/models\"]\n")]);
    let disk = lab.root().join("big-disk");
    write(&disk, &[("models/base", "")]);
    link(&disk, &lab.main.join("data"));
    say(&lab, &["new", "x"]);
    assert_eq!(names_in(&disk.join("models")), ["base"]);
}

#[test]
fn adopt_does_not_replace_a_directory_that_is_there() {
    let lab = Lab::new(&[(".gitignore", "data/\n"), ("agentree.toml", "[files]\nshare = [\"data/models\"]\n")]);
    write(&lab.main, &[("data/models/base", "base")]);
    let own = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
    write(&own, &[("data/models/tuned", "TRAINED FOR DAYS")]);
    say(&lab, &["adopt", own.to_str().unwrap()]);
    assert!(is_anywhere(lab.root(), "TRAINED FOR DAYS"));
}

#[test]
fn a_shared_directory_is_not_deleted_through_the_link_that_a_checkout_has() {
    let lab = Lab::new(&[(".gitignore", "models\n"), ("agentree.toml", "[files]\nshare = [\"models\"]\n")]);
    write(&lab.main, &[("models/base", "WEIGHTS")]);
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    // With a slash at its end, a path leads through a link.
    write(&lab.main, &[("agentree.toml", "[files]\nshare = [\"models/\"]\n")]);
    say(&lab, &["new", "y"]);
    assert!(is_anywhere(lab.root(), "WEIGHTS"));
}

#[test]
fn what_appears_at_the_path_of_a_deleted_checkout_is_left_alone() {
    let lab = shop();
    let server = with_database(&lab);
    let top = lab.checkout("x");
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "work"]);
    // The database cannot be deleted now, so the checkout is not forgotten yet.
    std::fs::rename(server.join("is-on"), server.join("is-off")).unwrap();
    say(&lab, &["rm", "--purge", "x"]);
    std::thread::sleep(Duration::from_millis(500));
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "x"]);
    write(&top, &[("plan.md", "MY OWN WORK")]);
    say(&lab, &["new", "y"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(is_anywhere(lab.root(), "MY OWN WORK"));
}

#[test]
fn a_kept_checkout_expires_without_the_one_that_another_clone_has_at_its_path() {
    let origin = shop();
    let trees = origin.root().join("trees");
    write(&origin.main, &[("agentree.toml", &format!("dir = {trees:?}\n"))]);
    origin.commit("one directory for the checkouts of all clones");
    let [lab, other] = [(); 2].map(|()| Lab::clone_of(&origin.main));
    let top = lab.checkout("x");
    write(&top, &[("idea.txt", "")]);
    say(&lab, &["rm", "x"]);
    std::fs::remove_dir_all(&top).unwrap();
    assert_eq!(other.checkout("x"), top);
    write(&top, &[("plan.md", "MY OWN WORK")]);
    older(&lab.main, "shop-1", 31);
    lab.checkout("y");
    lab.settle();
    assert_eq!(lab.slots().len(), 1, "it has not expired");
    assert_eq!(other.git_in(&top, &["status", "--porcelain"]), "?? plan.md");
}

#[test]
fn a_build_directory_that_is_a_link_is_not_emptied() {
    let lab = shop();
    let disk = lab.root().join("fast-disk");
    write(&disk, &[("BUILD_ID", "1"), ("cache/x", ""), ("server/page.js", "")]);
    link(&disk, &lab.main.join(".next"));
    say(&lab, &["new", "x"]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    assert_eq!(names_in(&disk), ["BUILD_ID", "cache", "server"]);
}

#[test]
fn a_copy_of_the_repository_does_not_delete_what_the_original_has_kept() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("plan.md", "PLAN")]);
    say(&lab, &["rm", "x"]);
    lab.settle();
    let copy = lab.root().join("copy");
    copy_dir(&lab.main, &copy);
    // In the original, work goes on. A month later, somebody uses the copy.
    say(&lab, &["new", "x"]);
    write(&top, &[("plan.md", "PLAN OF TODAY")]);
    older(&copy, "shop-1", 31);
    lab.agentree_in(&copy, &["new", "other"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(is_anywhere(lab.root(), "PLAN OF TODAY"));
}

#[test]
fn purge_in_a_copy_of_the_repository_does_not_delete_a_checkout_of_the_original() {
    let lab = shop();
    write(&lab.checkout("x"), &[("plan.md", "PLAN OF TODAY")]);
    let copy = lab.root().join("copy");
    copy_dir(&lab.main, &copy);
    lab.agentree_in(&copy, &["rm", "x"]);
    lab.agentree_in(&copy, &["rm", "--purge", "x"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(is_anywhere(lab.root(), "PLAN OF TODAY"));
}

// Data

#[test]
fn a_database_is_set_aside_together_with_its_log() {
    let python = if cfg!(windows) { "python" } else { "python3" };
    if common::is_missing(python) {
        return;
    }
    let lab = shop();
    let run = |dir: &Path, script: &str| {
        let script = format!("import os, sqlite3; db = sqlite3.connect('storage/dev.sqlite3'); {script}");
        let said = common::say(lab.command(python, dir).args(["-c", &script]));
        assert_eq!(said.code, 0, "{}", said.err);
        said.out
    };
    std::fs::create_dir(lab.main.join("storage")).unwrap();
    run(&lab.main, "db.execute('PRAGMA journal_mode=WAL'); db.execute('CREATE TABLE posts(title)'); db.close()");
    wait();
    let top = lab.checkout("x");
    // A server that is ended before it has put its log into the database.
    run(&top, "db.execute(\"INSERT INTO posts VALUES ('TYPED IN')\"); db.commit(); os._exit(0)");
    say(&lab, &["rm", "x"]);
    let kept = lab.main.join(".git/agentree/kept/shop-1");
    let found = run(&kept, "print(db.execute('SELECT title FROM posts').fetchall())");
    assert!(found.contains("TYPED IN"), "{found}");
}

#[test]
fn a_database_that_is_a_cache_keeps_its_log() {
    let lab = Lab::new(&[(".gitignore", "*.db*\n"), ("agentree.toml", "files.cache = ['dev.db']\n")]);
    write(&lab.main, &[("dev.db", &database("of the main checkout"))]);
    wait();
    write(&lab.checkout("x"), &[("dev.db", &database("own")), ("dev.db-wal", "TYPED IN")]);
    say(&lab, &["rm", "x"]);
    let top = lab.checkout("y");
    assert_eq!(["dev.db", "dev.db-wal"].map(|name| read(top.join(name))), [database("own"), "TYPED IN".into()]);
}

/// The first command in a worktree may start while the worktree is prepared. Here that is whenever git is asked.
#[cfg(unix)]
#[test]
fn rows_that_are_added_while_a_worktree_is_adopted_stay() {
    let lab = shop();
    write(&lab.main, &[("data/dev.db", &database("of the main checkout"))]);
    let (top, bin) = (lab.root().join("mine"), lab.root().join("bin"));
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    let add = "[ ! -e $DB ] || { echo ROW >>$DB; echo ROW >>$DB.log; }\nPATH=${PATH#*:} exec git \"$@\"";
    common::write_program(&bin, "git", add, "");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &top);
    command.arg("adopt").envs([("PATH", common::path_with(&bin)), ("DB", top.join("data/dev.db").into())]);
    assert_eq!(common::say(&mut command).code, 0);
    let count = |name: &str| read(top.join("data").join(name)).matches("ROW").count();
    assert!(count("dev.db.log") > 0 && count("dev.db") == count("dev.db.log"), "{}", count("dev.db"));
}

#[test]
fn a_database_stays_when_its_checkout_is_moved() {
    for way in ["by git", "by hand", "with the directory above"] {
        let mut lab = shop();
        let server = with_database(&lab);
        let code = move_into_code(&mut lab);
        let work = code.with_file_name("work");
        let (top, mut moved) = (lab.checkout("x"), code.join("feature"));
        let copy = copy_on(&server);
        lab.settle();
        match way {
            "by git" => drop(lab.git(&["worktree", "move", top.to_str().unwrap(), moved.to_str().unwrap()])),
            "by hand" => rename(&top, &moved),
            _ => {
                rename(&code, &work);
                lab.main = work.join("shop");
                moved = work.join("shop-1");
            }
        }
        say(&lab, &["new", "y"]);
        lab.settle();
        assert!(server.join(&copy).exists(), "moved {way}");
        assert_eq!(lab.checkout("x"), moved, "moved {way}");
    }
}

/// Makes a checkout look as if it had a copy of a database on a Postgres server that is not running now.
fn with_postgres_away(lab: &Lab, id: &str) {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let copy = json!({ "host": "127.0.0.1", "port": port, "user": "app", "source": "shop_dev", "name": "shop_dev_1" });
    describe(&lab.main, id, |slot| slot["databases"] = json!([copy]));
}

#[test]
fn the_database_of_a_checkout_for_an_earlier_commit_is_not_deleted_without_a_word() {
    let lab = shop();
    lab.agentree(&["new", "--detach", "main"]);
    with_postgres_away(&lab, "shop-1");
    lab.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
    let said = say(&lab, &["new", "--detach", "main"]);
    assert!(said.contains("ended with the earlier checkout of main: the database shop_dev_1\n"), "{said}");
}

/// Every run of tests writes to the database, so such checkouts must not pile up.
#[test]
fn the_checkout_of_an_agent_that_is_gone_stays_because_of_its_database_only_if_there_are_not_too_many() {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", "slots = 1\n")]);
    let top = lab.checkout("a");
    lab.settle();
    with_postgres_away(&lab, "shop-1");
    let holder = json!({ "pid": u32::MAX, "started": 1, "name": "claude" });
    describe(&lab.main, "shop-1", |slot| slot["lease"]["holder"] = holder);
    lab.checkout("b");
    say(&lab, &["tidy", lab.main.to_str().unwrap()]);
    lab.settle();
    assert!(top.exists());
    describe(&lab.main, "shop-1", |slot| slot["looked_at"] = json!(0));
    lab.checkout("c");
    lab.wait_for("cannot delete the database shop_dev_1: ");
    assert!(!lab.agentree(&["ls"]).out.contains("earlier checkout"));
    let note = "the database shop_dev_1 of an earlier checkout of a, in which somebody may have written, was deleted\n";
    assert!(!say(&lab, &["new", "d"]).contains(note));
    assert!(say(&lab, &["new", "a"]).contains(note));
    say(&lab, &["rm", "a"]);
    assert!(!say(&lab, &["new", "a"]).contains(note), "once is enough");
}

#[test]
fn a_database_is_not_dropped_without_a_word() {
    let lab = shop();
    let server = with_database(&lab);
    lab.checkout("x");
    let copy = copy_on(&server);
    std::fs::write(server.join(&copy), "ORDERS TYPED IN BY HAND").unwrap();
    let said = say(&lab, &["rm", "x"]);
    lab.settle();
    assert!(server.join(&copy).exists() || said.contains(&copy));
}

/// It goes together with the checkout, too.
#[test]
fn a_database_that_is_kept_with_work_is_named() {
    let lab = shop();
    let server = with_database(&lab);
    write(&lab.checkout("x"), &[("a.txt", "2\n")]);
    let said = say(&lab, &["rm", "x"]);
    assert!(said.contains(&format!("  db     {} is kept as long as the checkout\n", copy_on(&server))), "{said}");
}

/// The name of the only copy on the server of [`with_database`].
fn copy_on(server: &Path) -> String {
    let copies: Vec<String> = names_in(server).into_iter().filter(|name| name.starts_with("shop_dev_")).collect();
    assert_eq!(copies.len(), 1, "{copies:?}");
    copies[0].clone()
}

#[test]
fn a_database_stays_when_a_preparation_is_repeated_and_goes_with_its_checkout() {
    let lab = shop();
    let server = with_database(&lab);
    let settings = format!("setup = ['exit 1']\n{}", read(lab.main.join("agentree.toml")));
    write(&lab.main, &[("agentree.toml", &settings)]);
    say(&lab, &["new", "x"]);
    let copy = server.join(copy_on(&server));
    std::fs::write(&copy, "ORDERS TYPED IN BY HAND").unwrap();
    for args in [["new", "x"], ["adopt", "../shop-1"]] {
        say(&lab, &args);
        assert_eq!(read(&copy), "ORDERS TYPED IN BY HAND", "after {args:?}");
    }
    say(&lab, &["rm", "x"]);
    lab.settle();
    assert_eq!(names_in(&server), ["is-on", "shop_dev"]);
}

#[test]
fn whoever_goes_on_in_a_checkout_that_was_given_back_gets_a_new_database() {
    let lab = shop();
    let server = with_database(&lab);
    lab.checkout("x");
    std::fs::write(server.join(copy_on(&server)), "ORDERS TYPED IN BY HAND").unwrap();
    let busy = keep_busy(&lab);
    say(&lab, &["rm", "x"]);
    say(&lab, &["adopt", "../shop-1"]);
    let _ = busy.unlock();
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    lab.settle();
    assert_eq!(read(server.join(copy_on(&server))), "seed\n");
}

#[test]
fn a_database_that_cannot_be_deleted_is_listed() {
    let lab = shop();
    let server = with_database(&lab);
    lab.checkout("x");
    // This is how the command to delete it gets lost.
    std::fs::remove_file(lab.main.join("agentree.toml")).unwrap();
    let said = say(&lab, &["rm", "x"]);
    assert!(said.contains("if one cannot be deleted, agentree ls says why"), "{said}");
    let copy = copy_on(&server);
    lab.wait_for(&format!("cannot delete the database {copy}: "));
    assert!(server.join(copy).exists());
}

/// Such as a virtual machine to which the project was copied together with what agentree knows about its checkouts.
#[test]
fn a_database_is_not_deleted_from_another_system() {
    let lab = shop();
    let server = with_database(&lab);
    lab.checkout("x");
    let copy = copy_on(&server);
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    command.args(["rm", "--purge", "x"]).env("AGENTREE_HOME", lab.root().join("home of another system"));
    assert_eq!(common::say(&mut command).code, 0);
    lab.wait_for(&format!("cannot delete the database {copy}: its checkout was made on another system"));
    assert!(server.join(copy).exists());
    // Until the background process of the other system has ended.
    let cleaning = std::fs::File::open(lab.main.join(".git/agentree/cleaning.lock")).unwrap();
    cleaning.lock().unwrap();
    let _ = cleaning.unlock();
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    lab.settle();
    assert_eq!(names_in(&server), ["is-on", "shop_dev"]);
}

#[test]
fn a_worktree_that_is_adopted_again_gets_all_its_databases_again() {
    let lab = shop();
    let server = with_database(&lab);
    let settings = read(lab.main.join("agentree.toml"));
    let create = settings.lines().find(|line| line.starts_with("create")).unwrap();
    let other = format!("[[database]]\nname = \"other\"\n{create}\ndrop = 'exit 1'\n");
    write(&lab.main, &[("agentree.toml", &(settings.clone() + &other))]);
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", "x"]);
    lab.agentree_in(&top, &["adopt"]);
    say(&lab, &["rm", "x"]);
    lab.wait_for("cannot delete the database other_");
    lab.agentree_in(&top, &["adopt"]);
    let slot = lab.list().into_iter().find(|slot| slot["name"] == "x").unwrap();
    let is_there = |database: &serde_json::Value| server.join(database["name"].as_str().unwrap()).exists();
    let databases = slot["databases"].as_array().unwrap();
    assert!(databases.len() == 2 && databases.iter().all(is_there), "{databases:?}: {:?}", names_in(&server));
}

#[test]
fn databases_that_wait_to_be_deleted_have_no_ports_to_lose() {
    let mut lab = shop();
    let server = with_database(&lab);
    for branch in ["x", "y"] {
        lab.checkout(branch);
    }
    std::fs::remove_file(server.join("is-on")).unwrap();
    for branch in ["x", "y"] {
        say(&lab, &["rm", branch]);
    }
    names_in(&server).iter().skip(1).for_each(|copy| lab.wait_for(copy));
    let renamed = lab.root().join("renamed");
    rename(&lab.main, &renamed);
    lab.main = renamed;
    let said = lab.agentree(&["ls"]).out;
    assert!(!said.contains("its ports belong to another checkout"), "{said}");
    assert!(!lab.root().join("home/ports/0").exists());
}

#[test]
fn nobody_tries_to_delete_a_database_that_could_not_be_made() {
    let lab = shop();
    // Nobody listens there.
    write(&lab.main, &[(".env", "DATABASE_URL=postgres://localhost:1/shop\n")]);
    let said = say(&lab, &["new", "x"]);
    assert!(said.contains("no copy of the database shop: "), "{said}");
    say(&lab, &["rm", "x"]);
    lab.settle();
}

#[test]
fn a_branch_gets_a_new_copy_of_a_database_even_if_the_last_one_is_still_there() {
    let lab = shop();
    let server = with_database(&lab);
    lab.checkout("x");
    let old = copy_on(&server);
    // Nobody can delete it now.
    std::fs::rename(server.join(&old), server.join("shop_dev_elsewhere")).unwrap();
    std::fs::create_dir(server.join(&old)).unwrap();
    say(&lab, &["rm", "x"]);
    say(&lab, &["new", "y"]);
    let slot = lab.list().into_iter().find(|slot| slot["name"] == "y").unwrap();
    let new = slot["databases"][0]["name"].as_str().unwrap().to_owned();
    assert_ne!(new, old);
    assert_eq!(read(server.join(new)), "seed\n");
}

// Submodules

#[test]
fn commits_of_a_submodule_stay_even_if_they_have_a_tag() {
    let (_library, lab) = with_submodule();
    let top = lab.checkout("x");
    write(&top, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&top.join("lib"), "version 2");
    lab.git_in(&top.join("lib"), &["tag", "v2"]);
    lab.commit_in(&top, "use version 2");
    let commit = lab.git_in(&top, &["rev-parse", "HEAD:lib"]);
    say(&lab, &["rm", "x"]);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit");
}

#[test]
fn a_branch_that_is_kept_can_be_checked_out_with_its_submodules() {
    for (is_missing, args) in
        [(false, &["rm", "--purge", "x"][..]), (true, &["rm", "--purge", "x"]), (true, &["rm", "x"])]
    {
        let (_library, lab) = with_submodule();
        let top = lab.checkout("x");
        write(&top, &[("lib/lib.txt", "2\n")]);
        lab.commit_in(&top.join("lib"), "work in the submodule");
        lab.commit_in(&top, "use it");
        write(&top, &[("junk.txt", "")]);
        lab.settle();
        if is_missing {
            std::fs::create_dir(lab.root().join("far")).unwrap();
            rename(&top, &lab.root().join("far/away"));
        }
        lab.agentree(args);
        lab.settle();
        assert_eq!(read(lab.checkout("x").join("lib/lib.txt")), "2\n", "{args:?}, missing: {is_missing}");
    }
}

#[test]
fn what_was_made_in_a_submodule_does_not_get_to_the_next_branch() {
    let (_library, lab) = with_submodule();
    write(&lab.main, &[("lib/.env", "KEY=main\n")]);
    let lib = lab.checkout("x").join("lib");
    write(&lib, &[("lib.txt", "half done\n")]);
    lab.git_in(&lib, &["stash", "push", "-q"]);
    write(&lib, &[(".env", "KEY=typed-in\n")]);
    assert!(say(&lab, &["rm", "x"]).contains("kept"));
    let next = lab.checkout("y").join("lib");
    assert_eq!((lab.git_in(&next, &["stash", "list"]), read(next.join(".env"))), (String::new(), "KEY=main\n".into()));
}

#[cfg(unix)]
#[test]
fn a_submodule_is_downloaded_if_git_needs_a_file_of_it_that_cannot_be_read() {
    let (_library, lab) = with_submodule();
    write(&lab.main, &[(".git/modules/lib/hooks/post-merge", "")]);
    for (branch, file) in [("a", "hooks/post-merge"), ("b", "packed-refs")] {
        let file = lab.main.join(".git/modules/lib").join(file);
        let set_mode =
            |mode| std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        set_mode(0o000);
        let said = lab.agentree(&["new", branch]);
        set_mode(0o644);
        let top = PathBuf::from(said.out.trim_end());
        assert_eq!(said.err.contains("cannot copy lib: Permission denied"), branch == "b", "{}", said.err);
        assert_eq!(lab.git_in(&top.join("lib"), &["show", "HEAD:lib.txt"]), "1");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    }
}

#[test]
fn a_commit_in_a_submodule_stays_if_its_free_checkout_is_deleted_by_hand() {
    let (_library, lab) = with_submodule();
    lab.checkout("x");
    say(&lab, &["rm", "x"]);
    lab.settle();
    let top = lab.root().join("shop-2");
    write(&top, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&top.join("lib"), "an idea");
    let commit = lab.git_in(&top.join("lib"), &["rev-parse", "HEAD"]);
    delete(&top);
    say(&lab, &["new", "y"]);
    lab.settle();
    assert_eq!(lab.slots().len(), 1);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit");
}

/// The next branch gets a new copy of the submodule.
#[test]
fn a_commit_in_a_submodule_stays_if_it_is_made_after_the_checkout_was_given_back() {
    let (_library, lab) = with_submodule();
    let lib = lab.checkout("x").join("lib");
    let busy = keep_busy(&lab);
    say(&lab, &["rm", "x"]);
    write(&lib, &[("lib.txt", "2\n")]);
    lab.commit_in(&lib, "an idea");
    let commit = lab.git_in(&lib, &["rev-parse", "HEAD"]);
    // So the checkout looks as if nobody had been there.
    lab.git_in(&lib, &["checkout", "-q", "HEAD~1"]);
    let _ = busy.unlock();
    say(&lab, &["new", "y"]);
    lab.settle();
    assert_eq!(lab.slots().len(), 1);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit");
}

#[test]
fn commits_in_a_submodule_keep_their_name_if_paths_are_used_again() {
    let (_library, lab) = with_submodule();
    write(&lab.main, &[("agentree.toml", "reuse-paths = true\n")]);
    lab.commit("settings");
    for branch in ["a", "b", "c"] {
        let top = lab.checkout(branch);
        write(&top, &[("lib/lib.txt", branch)]);
        lab.commit_in(&top.join("lib"), "work in the submodule");
        lab.commit_in(&top, "use it");
        say(&lab, &["rm", branch]);
        lab.settle();
    }
    let commit = lab.git(&["rev-parse", "b:lib"]);
    let names = lab.git_in(&lab.main.join("lib"), &["for-each-ref", "--contains", &commit]);
    assert_ne!(names, "", "nothing leads to {commit}, which the branch b needs");
}
