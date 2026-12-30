//! Checkouts of a repository with submodules: the files in them, their commits, and what git ignores there.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, copy_dir, delete, names_in, read, rename, say, write};
use std::path::{Path, PathBuf};

/// Checks a branch in a new checkout, and one with the same files in a used one: git finds no changes, a file is as it
/// should be, and there is nothing else next to it in the used one.
fn check_twice(lab: &Lab, branch: &str, file: &str, text: &str) {
    lab.git(&["branch", "again", branch]);
    let check = |branch: &str| {
        let top = lab.checkout(branch);
        assert_eq!((lab.git_in(&top, &["status", "--porcelain"]), read(top.join(file))), (String::new(), text.into()));
        names_in(top.join(file).parent().unwrap())
    };
    let names = check(branch);
    lab.checkout("other");
    lab.agentree(&["rm", "other"]);
    lab.settle();
    assert_eq!(check("again"), names);
}

/// Makes a repository with a submodule `lib`, in which there is another one, `deep/inner`. The first two are those of
/// the submodules.
fn nested() -> (Lab, Lab, Lab) {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let inner = Lab::new(&[("inner.txt", "1\n")]);
    std::fs::copy(lab.root().join("gitconfig"), library.root().join("gitconfig")).unwrap();
    library.git(&["submodule", "add", "-q", inner.main.to_str().unwrap(), "deep/inner"]);
    library.commit("submodule");
    lab.git_in(&lab.main.join("lib"), &["pull", "-q"]);
    lab.commit("newer library");
    lab.git(&["submodule", "--quiet", "update", "--init", "--recursive"]);
    (inner, library, lab)
}

/// What git ignores in the submodule is ignored in the directory as well, but does not belong there.
#[test]
fn a_directory_takes_the_place_of_a_submodule() {
    let (_library, lab) = Lab::with_submodule(&[(".gitignore", "*.log\n"), ("lib.txt", "1\n")]);
    write(&lab.main, &[(".gitignore", "*.log\n")]);
    lab.commit("rules");
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[("lib/lib.txt", "2\n"), ("lib/more.txt", "")]);
    lab.commit("own files");
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["submodule", "--quiet", "update"]);
    write(&lab.main, &[("lib/debug.log", "of the library")]);
    check_twice(&lab, "own", "lib/lib.txt", "2\n");
}

/// On many volumes, both names lead to the same directory.
#[test]
fn a_directory_with_a_name_in_another_case_takes_the_place_of_a_submodule() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[("Lib/own.txt", "")]);
    lab.commit("own files");
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["submodule", "--quiet", "update"]);
    check_twice(&lab, "own", "Lib/own.txt", "");
}

#[test]
fn a_directory_takes_the_place_of_a_submodule_in_a_submodule() {
    let (_inner, library, lab) = nested();
    library.git(&["rm", "-q", "deep/inner"]);
    with_newer_library(&library, &lab, "deep/inner/inner.txt");
    check_twice(&lab, "newer", "lib/deep/inner/inner.txt", "2\n");
}

/// Git leaves the file there that leads to the repository of the submodule.
#[test]
fn git_works_on_the_project_in_a_directory_that_was_a_submodule_in_the_main_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[("lib/own.txt", "")]);
    lab.commit("own files");
    lab.git(&["branch", "x"]);
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["submodule", "--quiet", "update"]);
    lab.git(&["switch", "-q", "own"]);
    assert!(lab.main.join("lib/.git").exists());
    let project_in = |top: &Path| lab.git_in(&top.join("lib"), &["rev-parse", "--show-prefix"]);
    assert_eq!(project_in(&lab.checkout("x")), "lib/");
    lab.git(&["switch", "-q", "-c", "ignored"]);
    lab.git(&["rm", "-q", "--cached", "lib/own.txt"]);
    write(&lab.main, &[(".gitignore", "lib\n")]);
    lab.commit("ignored");
    lab.git(&["branch", "y", "own"]);
    lab.git(&["branch", "z"]);
    ["y", "z"].iter().for_each(|branch| assert_eq!(project_in(&lab.checkout(branch)), "lib/"));
}

/// Then git keeps the submodules of every checkout, also those of the first one, in the directory for this checkout.
#[test]
fn git_works_on_the_project_in_a_directory_that_was_a_submodule_if_the_repository_is_bare() {
    let (_library, mut lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[("lib/own.txt", "")]);
    lab.commit("own files");
    let project = lab.root().join("project");
    lab.git(&["clone", "-q", "--bare", ".", project.join(".git").to_str().unwrap()]);
    let first = project.join("first");
    lab.main = project;
    lab.git(&["worktree", "add", "-q", "first", "main"]);
    lab.git_in(&first, &["submodule", "--quiet", "update", "--init"]);
    lab.git_in(&first, &["switch", "-q", "own"]);
    assert!(first.join("lib/.git").exists());
    let project_in = |top: &Path| lab.git_in(&top.join("lib"), &["rev-parse", "--show-prefix"]);
    assert_eq!(project_in(&lab.checkout("x")), "lib/", "a new one");
    assert_eq!(read(lab.checkout("main").join("lib/lib.txt")), "1\n");
    lab.agentree(&["rm", "main"]);
    lab.settle();
    assert_eq!((project_in(&lab.checkout("y")), lab.slots().len()), ("lib/".into(), 2), "a used one");
}

/// Git has left it there when somebody went to a branch without it, and does not mention it because of a rule.
#[test]
fn a_submodule_that_is_still_in_the_main_checkout_stays_as_it_is() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    std::fs::create_dir(lab.main.join("vendor")).unwrap();
    lab.git(&["mv", "lib", "vendor/lib"]);
    write(&lab.main, &[(".gitignore", "vendor\n"), ("vendor/notes.txt", "")]);
    lab.commit("another place");
    lab.git(&["branch", "with-submodule"]);
    lab.git(&["rm", "-q", "--cached", "vendor/lib"]);
    lab.commit("without the library");
    let lib = lab.main.join("vendor/lib");
    write(&lib, &[("lib.txt", "2\n")]);
    lab.commit_in(&lib, "not pushed");
    write(&lib, &[("lib.txt", "edited\n")]);
    let found = (vec!["lib".to_owned(), "notes.txt".to_owned()], String::new());
    let check = |branch: &str| {
        lab.git(&["branch", branch, "with-submodule"]);
        let top = lab.checkout(branch);
        assert_eq!((names_in(&top.join("vendor")), lab.git_in(&top, &["status", "--porcelain"])), found);
        assert_eq!(read(top.join("vendor/lib/lib.txt")), "1\n");
        let state = (read(lib.join("lib.txt")), lab.git_in(&lib, &["log", "-1", "--format=%s"]));
        assert_eq!(state, ("edited\n".into(), "not pushed".into()));
    };
    check("a");
    // The path that git writes begins in the submodule. In a copy, this one still leads to the main checkout.
    let git_dir = lab.git_in(&lib, &["rev-parse", "--absolute-git-dir"]);
    std::fs::write(lib.join(".git"), format!("gitdir: {git_dir}\n")).unwrap();
    check("b");
    lab.checkout("other");
    lab.agentree(&["rm", "other"]);
    lab.settle();
    check("c");
}

#[test]
fn a_submodule_takes_the_place_of_a_directory() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["branch", "with-submodule"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[(".gitignore", "*.log\n"), ("lib/lib.txt", "2\n")]);
    lab.commit("own files");
    write(&lab.main, &[("lib/debug.log", "of main")]);
    check_twice(&lab, "with-submodule", "lib/lib.txt", "1\n");
}

/// In the main checkout, somebody works on the library. Git is told to bring that in line with what a branch wants.
#[test]
fn a_submodule_is_at_the_commit_that_the_branch_wants() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["config", "submodule.lib.update", "merge"]);
    write(&lab.main, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&lab.main.join("lib"), "not pushed");
    lab.git(&["branch", "x"]);
    check_twice(&lab, "x", "lib/lib.txt", "1\n");
}

#[test]
fn a_submodule_whose_download_to_the_main_checkout_was_interrupted_is_downloaded() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    delete(&lab.main.join("lib"));
    delete(&lab.main.join(".git/modules/lib"));
    // A git that is killed leaves a repository without commits.
    lab.git(&["init", "-q", "--separate-git-dir", ".git/modules/lib", "lib"]);
    assert_eq!(read(lab.checkout("x").join("lib/lib.txt")), "1\n");
}

#[test]
fn commits_of_a_submodule_that_nobody_has_pushed_get_to_every_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.checkout("early");
    lab.agentree(&["rm", "early"]);
    lab.settle();
    write(&lab.main, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&lab.main.join("lib"), "in the main checkout");
    lab.commit("use it");
    let top = lab.checkout("x");
    assert_eq!(read(top.join("lib/lib.txt")), "2\n");
    write(&top, &[("lib/lib.txt", "3\n")]);
    lab.commit_in(&top.join("lib"), "in another checkout");
    lab.commit_in(&top, "use it");
    lab.git(&["branch", "y", "x"]);
    assert_eq!(read(lab.checkout("y").join("lib/lib.txt")), "3\n");
}

#[test]
fn commits_of_a_submodule_that_only_a_branch_has_get_to_the_next_checkout() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    let top = lab.checkout("more");
    write(&top, &[("more/lib.txt", "2\n")]);
    lab.commit_in(&top.join("more"), "work in the submodule");
    lab.commit_in(&top, "use it");
    let next = lab.agentree(&["new", "next", "--from", "more"]).out;
    assert_eq!(read(Path::new(next.trim_end()).join("more/lib.txt")), "2\n");
}

/// Git allows a branch in one checkout only, and does not know that this one was left to the original.
#[test]
fn a_copy_of_the_main_checkout_can_check_out_a_branch_with_commits_in_a_new_submodule() {
    let (library, mut lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    lab.git_in(&lab.checkout("more").join("more"), &["commit", "-q", "--allow-empty", "-m", "not pushed"]);
    lab.settle();
    let copies = lab.root().join("copies");
    std::fs::create_dir(&copies).unwrap();
    copy_dir(&lab.main, &copies.join("shop"));
    lab.main = copies.join("shop");
    assert_eq!(lab.checkout("more").parent(), Some(&*copies));
}

/// Whoever checks the branch out later looks for the commit where the submodule of the main checkout came from.
#[test]
fn a_commit_in_a_submodule_that_only_a_fork_has_is_kept() {
    for remote in ["fork", "origin"] {
        let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        let fork = lab.root().join("fork");
        let fork = fork.to_str().unwrap();
        lab.git_in(lab.root(), &["clone", "-q", "--bare", library.main.to_str().unwrap(), fork]);
        let top = lab.checkout("x");
        let lib = top.join("lib");
        if remote == "origin" {
            lab.git_in(&top, &["submodule", "--quiet", "set-url", "lib", fork]);
        } else {
            lab.git_in(&lib, &["remote", "add", remote, fork]);
        }
        write(&lib, &[("lib.txt", "2\n")]);
        lab.commit_in(&lib, "a fix");
        lab.git_in(&lib, &["push", "-q", remote, "HEAD:refs/heads/fix"]);
        lab.commit_in(&top, "use it");
        lab.agentree(&["rm", "x"]);
        let next = lab.agentree(&["new", "--fresh", "x"]).out;
        assert_eq!(read(Path::new(next.trim_end()).join("lib/lib.txt")), "2\n", "the fork is called {remote}");
    }
}

/// Somebody only looks at them.
#[test]
fn branches_of_another_repository_do_not_get_into_the_submodule_of_the_main_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let other = Lab::new(&[("other.txt", "")]);
    let lib = lab.checkout("x").join("lib");
    lab.git_in(&lib, &["remote", "add", "-f", "upstream", other.main.to_str().unwrap()]);
    lab.agentree(&["rm", "x"]);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["for-each-ref", "refs/agentree"]), "");
}

/// Its name goes with the checkout, and nobody would look for the commit.
#[test]
fn a_commit_of_a_branch_in_a_submodule_is_kept_and_named() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let lib = lab.checkout("x").join("lib");
    lab.git_in(&lib, &["switch", "-q", "-c", "experiment"]);
    lab.git_in(&lib, &["commit", "-q", "--allow-empty", "-m", "an idea"]);
    let commit = lab.git_in(&lib, &["rev-parse", "HEAD"]);
    lab.git_in(&lib, &["switch", "-q", "--detach", "HEAD~1"]);
    let said = lab.agentree(&["rm", "x"]).err;
    let name = format!("refs/agentree/commits/{commit}");
    assert!(said.contains(&format!("a commit of the submodule lib, as {name}\n")), "{said}");
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["rev-parse", &name]), commit);
}

/// Git LFS has them next to the repository, and they do not come with a commit that is fetched.
#[test]
fn files_of_git_lfs_get_to_the_main_checkout_together_with_a_commit_in_a_submodule() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    let [lib, original] = [&top, &lab.main].map(|top| top.join("lib"));
    let git_dir = |lib: &Path| PathBuf::from(lab.git_in(lib, &["rev-parse", "--absolute-git-dir"]));
    write(&git_dir(&lib), &[("lfs/objects/ab/cd/abcd", "a picture")]);
    write(&lib, &[("lib.txt", "2\n")]);
    lab.commit_in(&lib, "a picture");
    lab.git_in(&lib, &["commit", "-q", "--amend", "-m", "a better name for it"]);
    lab.git_in(&lib, &["push", "-q", "origin", "HEAD:refs/heads/fix"]);
    lab.commit_in(&top, "use it");
    hand_over(&lab, "x");
    assert_eq!(read(git_dir(&original).join("lfs/objects/ab/cd/abcd")), "a picture");
    assert_eq!(lab.git_in(&original, &["show", &format!("{}:lib.txt", lab.git(&["rev-parse", "x:lib"]))]), "2");
}

#[test]
fn a_submodule_that_the_main_checkout_leaves_out_changes_nothing() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["submodule", "--quiet", "deinit", "lib"]);
    let settings = || lab.git(&["config", "--local", "--list"]);
    let before = settings();
    assert_eq!(names_in(&lab.checkout("x").join("lib")), [""; 0]);
    assert_eq!(settings(), before);
}

/// Git says nothing about files in the place of a submodule that is not there.
#[test]
fn files_in_the_place_of_a_submodule_are_work() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["submodule", "--quiet", "deinit", "lib"]);
    write(&lab.main, &[("lib/notes.txt", "of the main checkout")]);
    let top = lab.checkout("x");
    assert_eq!(names_in(&top.join("lib")), [""; 0]);
    write(&top, &[("lib/notes.txt", "of x")]);
    let said = lab.agentree(&["rm", "x"]).err;
    assert!(said.contains("files in the place of the submodule lib"), "{said}");

    lab.checkout("y");
    lab.agentree(&["rm", "y"]);
    lab.settle();
    let slots = lab.slots();
    let free = Path::new(slots.iter().find(|slot| slot["phase"] == "free").unwrap()["path"].as_str().unwrap());
    write(free, &[("lib/notes.txt", "of somebody")]);
    assert_eq!(names_in(&lab.checkout("z").join("lib")), [""; 0]);
    let notes = [&lab.main, &top, free].map(|top| read(top.join("lib/notes.txt")));
    assert_eq!(notes, ["of the main checkout", "of x", "of somebody"]);
}

/// Git does not even make an empty directory for it.
#[test]
fn a_submodule_outside_of_the_part_that_is_checked_out_leaves_no_trace() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    write(&lab.main, &[("docs/a.txt", ""), ("src/b.txt", "")]);
    lab.git(&["mv", "lib", "docs/lib"]);
    lab.commit("more files");
    lab.git(&["submodule", "--quiet", "deinit", "docs/lib"]);
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    let expected = [".git", ".gitmodules", "a.txt", "src"];
    assert_eq!(names_in(&lab.checkout("x")), expected);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    assert_eq!((names_in(&lab.checkout("y")), lab.slots().len()), (expected.map(str::to_owned).to_vec(), 1));
}

/// Git does not make the directory above it.
#[test]
fn a_submodule_outside_of_the_part_that_is_checked_out_is_there_without_a_download() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    write(&lab.main, &[("docs/a.txt", ""), ("src/b.txt", "")]);
    lab.commit("more files");
    lab.git(&["switch", "-q", "-c", "moved"]);
    lab.git(&["mv", "lib", "docs/lib"]);
    lab.commit("another place");
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["clean", "-qffd"]);
    lab.git(&["submodule", "--quiet", "deinit", "lib"]);
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    rename(&library.main.join(".git"), &library.root().join("gone"));
    check_twice(&lab, "moved", "docs/lib/lib.txt", "1\n");
}

/// The file of the submodule would look like an edit of the one that is left out.
#[test]
fn a_file_that_is_left_out_has_the_name_of_one_in_an_earlier_submodule() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[("lib/lib.txt", "2\n"), ("src/b.txt", "")]);
    lab.commit("own files");
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["submodule", "--quiet", "update"]);
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let changes = lab.git_in(&lab.checkout("own"), &["status", "--porcelain"]);
    assert_eq!((changes, lab.slots().len()), (String::new(), 1));
}

/// Git leaves the directory of a submodule there when the next branch does not have it. For the branch of a checkout, the
/// submodule may have other rules.
#[test]
fn ignored_files_that_a_submodule_has_left_in_the_main_checkout_stay_there() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n"), (".gitignore", "*.log\n")]);
    library.git(&["rm", "-q", ".gitignore"]);
    with_newer_library(&library, &lab, "lib.txt");
    write(&lab.main, &[("lib/my.log", "")]);
    lab.git(&["switch", "-q", "--detach", "HEAD~1"]);
    check_twice(&lab, "newer", "lib/lib.txt", "2\n");
}

/// Only in the project itself such a mark means that a file is left out.
#[test]
fn a_marked_file_in_a_submodule_gets_to_the_next_branch() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_newer_library(&library, &lab, "lib.txt");
    lab.git(&["sparse-checkout", "set", "--cone", "src"]);
    lab.git_in(&lab.checkout("x").join("lib"), &["update-index", "--skip-worktree", "lib.txt"]);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    assert_eq!((read(lab.checkout("newer").join("lib/lib.txt")), lab.slots().len()), ("2\n".into(), 1));
}

/// Git would not show what the next branch changes in such a file, or would leave files out.
#[test]
fn marks_that_somebody_has_made_in_a_submodule_are_not_for_the_next_branch() {
    let marks = [
        &["update-index", "--assume-unchanged", "src/a.txt"][..],
        &["update-index", "--skip-worktree", "src/a.txt"],
        &["sparse-checkout", "set", "--cone", "src"],
    ];
    for args in marks {
        let (_library, lab) = Lab::with_submodule(&[("docs/b.txt", ""), ("src/a.txt", "")]);
        lab.git_in(&lab.checkout("x").join("lib"), args);
        hand_over(&lab, "x");
        let lib = lab.checkout("next").join("lib");
        assert_eq!(lab.git_in(&lib, &["ls-files", "-v"]), "H docs/b.txt\nH src/a.txt", "{args:?}");
        assert!(lib.join("docs/b.txt").exists(), "{args:?}");
    }
}

/// Git does not show what is in the empty place of a submodule.
#[test]
fn a_submodule_that_is_left_out_has_no_files_of_an_earlier_branch() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "own"]);
    lab.git(&["rm", "-q", "lib"]);
    write(&lab.main, &[(".gitignore", "node_modules\n"), ("lib/package.json", "{}")]);
    lab.commit("own files");
    write(&lab.main, &[("lib/node_modules/a/package.json", "{}")]);
    assert_eq!(names_in(&lab.checkout("x").join("lib")), ["node_modules", "package.json"]);
    lab.git(&["switch", "-q", "main"]);
    std::fs::remove_dir_all(lab.main.join("lib")).unwrap();
    std::fs::create_dir(lab.main.join("lib")).unwrap();
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let top = lab.checkout("y");
    assert_eq!((names_in(&top.join("lib")), lab.slots().len()), (Vec::new(), 1));
}

#[test]
fn submodules_of_submodules_are_there_without_a_download() {
    let (inner, library, lab) = nested();
    for repository in [&library, &inner] {
        rename(&repository.main.join(".git"), &repository.root().join("gone"));
    }
    write(&lab.main, &[("lib/deep/inner/inner.txt", "edited\n")]);
    let top = lab.checkout("x");
    assert_eq!(read(top.join("lib/deep/inner/inner.txt")), "1\n");
    write(&top, &[("lib/deep/inner/inner.txt", "2\n")]);
    lab.commit_in(&top.join("lib/deep/inner"), "work in the checkout");
    assert_eq!(read(lab.main.join("lib/deep/inner/inner.txt")), "edited\n");
}

#[test]
fn submodules_belong_to_their_checkouts_after_the_main_checkout_was_renamed() {
    let (_library, mut lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let tops = ["a", "b"].map(|branch| lab.checkout(branch));
    lab.settle();
    let place = lab.root().join("store");
    rename(&lab.main, &place);
    lab.main = place;
    lab.agentree(&["ls"]);
    for top in tops {
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "{}", top.display());
    }
}

/// So it is with a clone that became a submodule later. The name stays the same when it is moved. If somebody has only
/// given the clone to git, there is no name.
#[test]
fn a_submodule_can_have_its_git_directory_among_its_files() {
    for has_name in [true, false] {
        let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        let url = library.main.to_str().unwrap();
        lab.git(&["clone", "-q", url, "clone"]);
        if has_name {
            lab.git(&["submodule", "--quiet", "add", url, "clone"]);
            lab.git(&["mv", "clone", "own"]);
        } else {
            rename(&lab.main.join("clone"), &lab.main.join("own"));
        }
        lab.commit("a clone");
        assert!(lab.main.join("own/.git").is_dir(), "the test proves nothing");
        write(&lab.main, &[("own/lib.txt", "edited\n")]);
        let top = lab.checkout("x");
        let state = (lab.git_in(&top, &["status", "--porcelain"]), read(top.join("own/lib.txt")));
        assert_eq!(state, ("".into(), "1\n".into()));
        write(&top, &[("own/lib.txt", "2\n")]);
        lab.commit_in(&top.join("own"), "work in the submodule");
        lab.commit_in(&top, "use it");
        lab.agentree(&["rm", "x"]);
        assert_eq!(read(lab.checkout("x").join("own/lib.txt")), "2\n");
        assert_eq!(read(lab.main.join("own/lib.txt")), "edited\n");
    }
}

/// Makes a branch that wants another version of the library than the main checkout has.
fn with_newer_library(library: &Lab, lab: &Lab, file: &str) {
    write(&library.main, &[(file, "2\n")]);
    library.commit("second");
    let commit = library.git(&["rev-parse", "HEAD"]);
    lab.git(&["switch", "-q", "-c", "newer"]);
    lab.git(&["update-index", "--cacheinfo", &format!("160000,{commit},lib")]);
    lab.git(&["commit", "-q", "-m", "newer library"]);
    lab.git(&["switch", "-q", "main"]);
}

#[test]
fn a_submodule_that_could_not_be_fetched_comes_with_the_next_attempt() {
    let (library, lab) = Lab::with_submodule(&[(".gitignore", ".env\n"), ("lib.txt", "1\n")]);
    with_newer_library(&library, &lab, "lib.txt");
    write(&lab.main, &[("lib/.env", "KEY=1\n")]);
    let away = library.root().join("away");
    rename(&library.main, &away);
    let first = lab.agentree_in(&lab.main, &["new", "newer"]);
    assert_eq!(first.code, 3, "{}", first.err);
    rename(&away, &library.main);
    let top = lab.checkout("newer");
    assert_eq!(top.to_str().unwrap(), first.out.trim_end());
    assert_eq!((read(top.join("lib/lib.txt")), read(top.join("lib/.env"))), ("2\n".into(), "KEY=1\n".into()));
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

/// Git would write its own files over them without a word.
#[test]
fn files_that_somebody_has_put_in_the_place_of_a_missing_submodule_stay() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_newer_library(&library, &lab, "lib.txt");
    let away = library.root().join("away");
    let new = || lab.agentree_in(&lab.main, &["new", "newer"]);
    rename(&library.main, &away);
    let top = new().out;
    let top = Path::new(top.trim_end());
    write(top, &[("lib/lib.txt", "mine\n")]);
    rename(&away, &library.main);
    let said = new();
    assert!(said.code == 3 && said.err.contains("there are files in the place of "), "{}", said.err);
    assert_eq!(read(top.join("lib/lib.txt")), "mine\n");
}

/// Gives the checkout of a branch back, after which the next branch must get it.
fn hand_over(lab: &Lab, branch: &str) {
    lab.checkout(branch);
    lab.agentree(&["rm", branch]);
    lab.settle();
    let next = lab.checkout("next");
    assert_eq!((lab.slots().len(), lab.git_in(&next, &["status", "--porcelain"])), (1, String::new()));
}

/// What was built from it would be built again after it was copied.
#[cfg(unix)]
#[test]
fn a_submodule_in_which_nobody_has_worked_stays_for_the_next_branch() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    let file = |top: &Path| std::os::unix::fs::MetadataExt::ino(&top.join("lib/lib.txt").metadata().unwrap());
    let before = file(&top);
    lab.git_in(&top.join("lib"), &["status"]);
    write(&top, &[("a.txt", "work\n")]);
    lab.commit_in(&top, "work");
    hand_over(&lab, "x");
    assert_eq!(file(&lab.checkout("next")), before);
}

#[test]
fn branches_and_settings_in_a_submodule_are_not_for_the_next_branch() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let lib = lab.checkout("x").join("lib");
    lab.git_in(&lib, &["switch", "-q", "-c", "fix"]);
    lab.git_in(&lib, &["config", "user.name", "X"]);
    hand_over(&lab, "x");
    let lib = lab.checkout("next").join("lib");
    let setting = lab.git_in(&lib, &["config", "--default", "none", "--get", "user.name"]);
    assert_eq!((lab.git_in(&lib, &["branch", "--list", "fix"]), setting), (String::new(), "none".into()));
    assert_eq!(read(lib.join("lib.txt")), "1\n");
}

/// The worktree would lose its repository.
#[test]
fn a_checkout_is_kept_if_somebody_has_made_a_worktree_of_its_submodule() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let own = lab.root().join("own");
    lab.git_in(&lab.checkout("x").join("lib"), &["worktree", "add", "-q", own.to_str().unwrap()]);
    let said = lab.agentree(&["rm", "x"]).err;
    assert!(said.contains("with a worktree of lib"), "{said}");
    assert_eq!(lab.git_in(&own, &["status", "--porcelain"]), "");
}

#[test]
fn a_checkout_is_used_again_after_a_submodule_was_removed() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["rm", "-q", "lib"]);
    lab.commit("without the library");
    hand_over(&lab, "x");
}

#[test]
fn a_checkout_with_a_submodule_is_used_again_after_a_change_of_the_rules_for_line_ends() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &[(".gitattributes", "*.txt text eol=crlf\n")]);
    lab.commit("rules");
    lab.git(&["switch", "-q", "main"]);
    hand_over(&lab, "other");
}

/// Makes a branch `more` with a submodule of the same name that the main checkout has never had.
fn with_another_submodule(library: &Lab, lab: &Lab) {
    lab.git(&["switch", "-q", "-c", "more"]);
    lab.git(&["submodule", "--quiet", "add", library.main.to_str().unwrap(), "more"]);
    lab.commit("another submodule");
    lab.git(&["switch", "-q", "main"]);
    rename(&lab.main.join(".git/modules/more"), &lab.root().join("elsewhere"));
    rename(&lab.main.join("more"), &lab.root().join("files"));
}

#[test]
fn a_checkout_is_used_again_after_a_branch_with_another_submodule() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    hand_over(&lab, "more");
}

/// Some clones get the files of a commit only when somebody needs them. That fails without a network.
#[test]
fn a_checkout_is_used_again_although_files_that_origin_has_cannot_be_copied() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    let lib = top.join("lib");
    write(&lib, &[("lib.txt", "2\n")]);
    lab.commit_in(&lib, "a fix");
    lab.git_in(&lib, &["push", "-q", "origin", "HEAD:refs/heads/fix"]);
    lab.commit_in(&top, "use it");
    let id = lab.git_in(&lib, &["rev-parse", "HEAD:lib.txt"]);
    let object =
        lib.join(lab.git_in(&lib, &["rev-parse", "--git-path", &format!("objects/{}/{}", &id[..2], &id[2..])]));
    rename(&object, &object.with_extension("gone"));
    hand_over(&lab, "x");
}

/// The server may take long to answer. Git asks it for what is missing in a clone without all objects.
#[test]
fn nobody_waits_for_the_origin_of_a_submodule_when_a_checkout_is_given_back() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_newer_library(&library, &lab, "lib.txt");
    lab.checkout("newer");
    let (original, asked) = (lab.main.join("lib"), lab.root().join("asked"));
    let program = format!("echo >'{}'; false", asked.to_str().unwrap().replace('\\', "/"));
    for (name, value) in [("promisor", "true"), ("partialclonefilter", "blob:none"), ("uploadpack", &program)] {
        lab.git_in(&original, &["config", &format!("remote.origin.{name}"), value]);
    }
    lab.agentree(&["rm", "newer"]);
    assert!(!asked.exists());
    assert_eq!(lab.git_in(&original, &["cat-file", "-t", &lab.git(&["rev-parse", "newer:lib"])]), "commit");
}

/// Makes a checkout of the branch `more` with a commit in its submodule that is nowhere else, and that the branch uses.
fn with_commit_in_another_submodule() -> (Lab, Lab, PathBuf) {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    let top = lab.checkout("more");
    write(&top, &[("more/lib.txt", "2\n")]);
    lab.commit_in(&top.join("more"), "not pushed");
    lab.commit_in(&top, "use it");
    lab.settle();
    (library, lab, top)
}

#[test]
fn a_commit_in_a_new_submodule_comes_back_with_its_branch() {
    type Change = fn(&Lab, &Lab, &Path);
    let cases: [(&str, Change); 4] = [
        ("only a fork has the commit", |library, lab, top| {
            let (more, fork) = (top.join("more"), lab.root().join("fork"));
            let fork = fork.to_str().unwrap();
            lab.git_in(lab.root(), &["clone", "-q", "--bare", library.main.to_str().unwrap(), fork]);
            lab.git_in(&more, &["remote", "add", "fork", fork]);
            lab.git_in(&more, &["push", "-q", "fork", "HEAD:refs/heads/fix"]);
        }),
        ("only the log leads to the commit", |_, lab, top| {
            lab.git_in(top, &["switch", "-q", "-c", "other", "HEAD~1"]);
            lab.git_in(top, &["submodule", "--quiet", "update"]);
        }),
        ("the files of the submodule were removed", |_, lab, top| {
            lab.git_in(top, &["submodule", "--quiet", "deinit", "--force", "more"]);
        }),
        ("the directory of the checkout is gone", |_, lab, top| {
            std::fs::create_dir(lab.root().join("far")).unwrap();
            rename(top, &lab.root().join("far/away"));
        }),
    ];
    for (case, change) in cases {
        let (library, lab, top) = with_commit_in_another_submodule();
        change(&library, &lab, &top);
        lab.agentree(&["rm", "shop-1"]);
        let next = lab.agentree(&["new", "--fresh", "more"]).out;
        assert_eq!(read(Path::new(next.trim_end()).join("more/lib.txt")), "2\n", "{case}");
        assert!(!lab.slots().iter().any(|slot| slot["phase"] == "kept"), "{case}: {:#?}", lab.slots());
    }
}

/// An agent in a sandbox can write settings and hooks there, with which git starts programs.
#[test]
fn the_main_checkout_gets_a_new_submodule_without_programs() {
    let (library, lab, top) = with_commit_in_another_submodule();
    let more = top.join("more");
    lab.git_in(&more, &["config", "core.fsmonitor", "a program"]);
    lab.git_in(&more, &["config", "remote.origin.uploadpack", "a program"]);
    write(Path::new(&lab.git_in(&more, &["rev-parse", "--absolute-git-dir"])), &[("hooks/post-checkout", "")]);
    lab.agentree(&["rm", "more"]);
    rename(&library.main, &library.root().join("away"));
    lab.git(&["switch", "-q", "more"]);
    lab.git(&["submodule", "--quiet", "update", "--init"]);
    assert_eq!(read(lab.main.join("more/lib.txt")), "2\n");
    let own = lab.main.join(".git/modules/more");
    assert!(!read(own.join("config")).contains("a program") && names_in(&own.join("hooks")).is_empty());
}

/// It would look for commits and save them, but nobody has asked for that.
#[test]
fn the_list_of_checkouts_changes_nothing_in_submodules() {
    let (_library, lab, top) = with_commit_in_another_submodule();
    std::fs::create_dir(lab.root().join("far")).unwrap();
    rename(&top, &lab.root().join("far/away"));
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("directory is missing "), "{list}");
    assert!(!lab.main.join(".git/modules/more").exists());
}

/// The same with something in the place where the main checkout would have the submodule.
fn with_commit_that_cannot_be_saved() -> (Lab, Lab, PathBuf) {
    let (library, lab, top) = with_commit_in_another_submodule();
    write(&lab.main, &[(".git/modules/more/own", "")]);
    (library, lab, top)
}

#[test]
fn a_checkout_that_is_gone_stays_in_the_list_as_long_as_only_it_has_commits_of_a_submodule() {
    let (_library, lab, top) = with_commit_that_cannot_be_saved();
    std::fs::create_dir(lab.root().join("far")).unwrap();
    rename(&top, &lab.root().join("far/away"));
    let is_refused = |args: &[&str]| {
        let said = lab.agentree_in(&lab.main, args);
        let advice = "agentree rm --purge --force more";
        assert!(said.code == 1 && said.err.contains(advice), "{args:?}: {}", said.err);
    };
    is_refused(&["rm", "more"]);
    is_refused(&["rm", "--force", "more"]);
    is_refused(&["rm", "--purge", "more"]);
    // This finds that the directory is gone.
    lab.checkout("next");
    is_refused(&["rm", "--purge", "more"]);
    let mut slot = lab.slots().remove(0);
    slot["used"] = (slot["used"].as_u64().unwrap() - 31 * 86_400).into();
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    lab.checkout("next");
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("directory is missing, forgotten in "), "{list}");
    lab.agentree(&["rm", "--purge", "--force", "more"]);
    lab.settle();
    assert_eq!(lab.slots().len(), 1);
}

/// Whoever forces it gives up only what cannot be saved.
#[test]
fn a_commit_without_a_branch_stays_although_those_of_a_submodule_go() {
    let (_library, lab, top) = with_commit_that_cannot_be_saved();
    lab.git_in(&top, &["switch", "-q", "--detach"]);
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "an idea"]);
    let commit = lab.git_in(&top, &["rev-parse", "HEAD"]);
    lab.agentree(&["rm", "--purge", "--force", "more"]);
    assert_eq!(lab.git(&["for-each-ref", "--format=%(objectname)", "refs/agentree"]), commit);
}

/// Every submodule has a stash of its own, which must not get mixed up with that of the main checkout.
#[test]
fn a_stash_in_a_submodule_that_the_main_checkout_does_not_have_gets_a_name_there() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    let more = lab.checkout("more").join("more");
    write(&more, &[("lib.txt", "half done\n")]);
    lab.git_in(&more, &["stash", "push", "-q"]);
    let name = format!("refs/agentree/commits/{}", lab.git_in(&more, &["rev-parse", "stash"]));
    let said = lab.agentree(&["rm", "--purge", "more"]).err;
    assert!(said.contains(&name), "{said}");
    let own = lab.main.join(".git/modules/more");
    assert_eq!(lab.git_in(&own, &["show", &format!("{name}:lib.txt")]), "half done");
    assert_eq!(lab.git_in(&own, &["for-each-ref", "refs/stash"]), "");
}

/// Git has to download the submodule then, and its commits do not belong into the clone.
#[test]
fn a_clone_of_another_project_in_the_main_checkout_is_not_taken_for_a_submodule() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    with_another_submodule(&library, &lab);
    let other = Lab::new(&[("other.txt", "")]);
    lab.git(&["clone", "-q", other.main.to_str().unwrap(), "more"]);
    let names = || lab.git_in(&lab.main.join("more"), &["for-each-ref"]);
    let before = names();
    let top = lab.checkout("more");
    assert_eq!(read(top.join("more/lib.txt")), "1\n");
    write(&top, &[("more/lib.txt", "2\n")]);
    lab.commit_in(&top.join("more"), "work in the submodule");
    lab.commit_in(&top, "use it");
    lab.agentree(&["rm", "more"]);
    assert_eq!((read(lab.checkout("more").join("more/lib.txt")), names()), ("2\n".into(), before));
}

#[test]
fn commits_in_a_submodule_are_kept_if_two_checkouts_are_given_back_at_the_same_time() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let branches = ["a", "b"];
    for branch in branches {
        let top = lab.checkout(branch);
        write(&top, &[("lib/lib.txt", branch)]);
        lab.commit_in(&top.join("lib"), "work in the submodule");
        lab.commit_in(&top, "use it");
    }
    std::thread::scope(|scope| branches.iter().for_each(|branch| drop(scope.spawn(|| lab.agentree(&["rm", branch])))));
    for branch in branches {
        let commit = lab.git(&["rev-parse", &format!("{branch}:lib")]);
        assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit", "{branch}");
    }
}

/// Makes a repository with the submodules `lib` and `libs/a`, and a branch `one` in which `libs` is a submodule itself. Git
/// keeps the repository of `libs/a` in a directory that is the place for the repository of `libs`.
fn with_libraries() -> (Lab, Lab) {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let (url, other) = (library.main.to_str().unwrap(), lab.root().join("other"));
    lab.git(&["submodule", "--quiet", "add", url, "libs/a"]);
    lab.commit("some libraries");
    lab.git(&["clone", "-q", ".", other.to_str().unwrap()]);
    lab.git_in(&other, &["rm", "-q", "libs/a"]);
    std::fs::remove_dir(other.join("libs")).unwrap();
    lab.git_in(&other, &["submodule", "--quiet", "add", url, "libs"]);
    lab.commit_in(&other, "one library");
    lab.git(&["fetch", "-q", other.to_str().unwrap(), "HEAD:one"]);
    (library, lab)
}

#[test]
fn one_submodule_takes_the_place_of_a_directory_with_others() {
    let (_library, lab) = with_libraries();
    write(&lab.main, &[("libs/a/lib.txt", "2\n")]);
    lab.commit_in(&lab.main.join("libs/a"), "work in the main checkout");

    check_twice(&lab, "one", "libs/lib.txt", "1\n");
    lab.agentree(&["rm", "one"]);
    let top = lab.checkout("again");
    write(&top, &[("libs/lib.txt", "3\n")]);
    lab.commit_in(&top.join("libs"), "work in the checkout");
    lab.commit_in(&top, "use it");
    let said = lab.agentree(&["rm", "again"]).err;
    assert!(said.contains("commits that only it has: git could not use a repository in "), "{said}");
    assert_eq!(read(lab.checkout("again").join("libs/lib.txt")), "3\n");
    lab.agentree(&["rm", "again"]);
    lab.agentree(&["rm", "--purge", top.to_str().unwrap()]);
    assert!(!top.exists());
    assert_eq!(lab.git_in(&lab.main.join("libs/a"), &["log", "-1", "--format=%s"]), "work in the main checkout");
}

/// Git refuses to work with a repository that is in another one.
#[test]
fn a_directory_with_submodules_takes_the_place_of_one() {
    for is_in_main in [true, false] {
        let (_library, lab) = with_libraries();
        lab.git(&["branch", "x"]);
        if !is_in_main {
            // Then git has to download it.
            lab.git(&["reset", "-q", "--hard", "HEAD~1"]);
            delete(&lab.main.join("libs"));
            delete(&lab.main.join(".git/modules/libs"));
        }
        lab.checkout("one");
        lab.agentree(&["rm", "one"]);
        lab.settle();
        let top = lab.checkout("x");
        write(&top, &[("libs/a/lib.txt", "2\n")]);
        lab.commit_in(&top.join("libs/a"), "work in the submodule");
        lab.commit_in(&top, "use it");
        lab.agentree(&["rm", "x"]);
        lab.settle();
        if is_in_main {
            let commit = lab.git(&["rev-parse", "x:libs/a"]);
            assert_eq!(lab.git_in(&lab.main.join("libs/a"), &["cat-file", "-t", &commit]), "commit");
        }
        assert_eq!(read(lab.checkout("x").join("libs/a/lib.txt")), "2\n", "in the main checkout: {is_in_main}");
    }
}

#[test]
fn commits_in_a_submodule_are_kept_although_the_branch_has_removed_it() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    write(&top, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&top.join("lib"), "work in the submodule");
    lab.commit_in(&top, "use it");
    lab.git_in(&top, &["rm", "-q", "lib"]);
    lab.commit_in(&top, "without the library");
    // Not even this is a reason to lose them.
    std::fs::write(lab.root().join("gitconfig"), "[protocol \"file\"]\n\tallow = never\n").unwrap();
    lab.agentree(&["rm", "x"]);
    let commit = lab.git(&["rev-parse", "x~1:lib"]);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit");
}

/// Then only the log of git and the branch that uses it lead to it.
#[test]
fn a_commit_in_a_submodule_is_kept_although_another_one_was_checked_out_later() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    write(&top, &[("lib/lib.txt", "2\n")]);
    lab.commit_in(&top.join("lib"), "work in the submodule");
    lab.commit_in(&top, "use it");
    lab.git_in(&top, &["switch", "-q", "-c", "y", "main"]);
    lab.git_in(&top, &["submodule", "--quiet", "update"]);
    lab.agentree(&["rm", "y"]);
    let commit = lab.git(&["rev-parse", "x:lib"]);
    assert_eq!(lab.git_in(&lab.main.join("lib"), &["cat-file", "-t", &commit]), "commit");
}

/// Git would cut off the history there as well, and refuse to bring newer commits together with those that are there.
#[test]
fn the_history_of_a_submodule_in_the_main_checkout_stays_complete() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    write(&library.main, &[("lib.txt", "2\n")]);
    library.commit("second");
    let top = lab.checkout("x");
    let (lib, original) = (top.join("lib"), lab.main.join("lib"));
    lab.git_in(&lib, &["fetch", "-q", "--depth", "1", "origin", "HEAD"]);
    lab.git_in(&lib, &["checkout", "-q", "FETCH_HEAD"]);
    lab.git_in(&lib, &["commit", "-q", "--allow-empty", "-m", "work in the submodule"]);
    lab.commit_in(&top, "use it");
    let is_shallow = || lab.git_in(&original, &["rev-parse", "--is-shallow-repository"]);
    let said = lab.agentree(&["rm", "x"]).err;
    assert_eq!(is_shallow(), "false");
    assert!(said.contains("commits that only it has: ") && said.contains("fetch --unshallow"), "{said}");

    assert_eq!(lab.checkout("x"), top);
    lab.git_in(&lib, &["fetch", "-q", "--unshallow"]);
    lab.agentree(&["rm", "x"]);
    let commit = lab.git(&["rev-parse", "x:lib"]);
    assert_eq!([lab.git_in(&original, &["cat-file", "-t", &commit]), is_shallow()], ["commit", "false"]);
}

/// Origin has the commit, but nobody else has the text. The other tag is from there.
#[test]
fn a_tag_that_somebody_has_made_in_a_submodule_is_kept() {
    for is_adopted in [false, true] {
        let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        let mut release = library.command("git", &library.main);
        release.env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z").args(["tag", "-a", "-m", "released", "v1"]);
        assert_eq!(say(&mut release).code, 0);
        let top = if is_adopted { adopted(&lab, "x") } else { lab.checkout("x") };
        lab.git_in(&top.join("lib"), &["fetch", "-q", "--tags"]);
        lab.git_in(&top.join("lib"), &["tag", "-a", "-m", "what is new", "v2"]);
        if is_adopted {
            // As long as its files are there, it is up to its owner.
            delete(&top);
        }
        lab.agentree(&["rm", "x"]);
        let kept = lab.git_in(&lab.main.join("lib"), &["for-each-ref", "--format=%(contents)", "refs/agentree"]);
        assert_eq!(kept, "what is new", "adopted: {is_adopted}");
    }
}

/// A worktree with a new branch that somebody has made with git, and that agentree has prepared.
fn adopted(lab: &Lab, branch: &str) -> PathBuf {
    let top = lab.root().join("mine");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "-b", branch]);
    let said = lab.agentree_in(&top, &["adopt"]);
    assert_eq!(said.code, 0, "{}", said.err);
    top
}

#[test]
fn a_file_of_a_submodule_with_which_git_had_only_begun_becomes_complete() {
    let text = "a line\n".repeat(1000);
    let files = ["begun.txt", "edited.txt", "empty.txt", "missing.txt", "shortened.txt"];
    let (_library, lab) = Lab::with_submodule(&files.map(|name| (name, &*text)));
    let top = adopted(&lab, "x");
    // It is the last file that git writes.
    std::fs::remove_file(lab.main.join(".git/worktrees/mine/modules/lib/index")).unwrap();
    std::fs::remove_file(top.join("lib/missing.txt")).unwrap();
    // Systems write whole pages.
    let (begun, edited, shortened) = (&text[..4096], &*"x".repeat(4096), &text[..4000]);
    let left = [("begun.txt", begun), ("edited.txt", edited), ("empty.txt", ""), ("shortened.txt", shortened)];
    write(&top.join("lib"), &left);
    assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
    assert_eq!(lab.git_in(&top.join("lib"), &["status", "--porcelain"]), " M edited.txt\n M shortened.txt");
}

/// Left by a git that was killed.
#[test]
fn a_stale_lock_in_a_submodule_stops_nobody() {
    for format in ["files", "reftable"] {
        let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        // Fails if the references have this format already, or if git does not know it.
        let migrate = ["refs", "migrate", &format!("--ref-format={format}")];
        let _ = lab.command("git", &lab.main.join("lib")).args(migrate).output();
        with_newer_library(&library, &lab, "lib.txt");
        // Only the main checkout has this one, so it cannot be downloaded.
        write(&lab.main, &[("lib/lib.txt", "3\n")]);
        lab.commit_in(&lab.main.join("lib"), "third");
        lab.commit("third library");
        let lock = |top: &Path| {
            let dir = lab.git_in(&top.join("lib"), &["rev-parse", "--absolute-git-dir"]);
            let locks = ["HEAD.lock", "index.lock", "packed-refs.lock", "reftable/tables.list.lock"];
            write(Path::new(&dir), &locks.map(|name| (name, "")));
        };
        lock(&lab.main);
        for (branch, text) in [("other", "3\n"), ("newer", "2\n"), ("other", "3\n")] {
            let top = lab.checkout(branch);
            assert_eq!(read(top.join("lib/lib.txt")), text);
            lab.git_in(&top.join("lib"), &["pack-refs", "--all"]);
            lock(&top);
            lab.agentree(&["rm", branch]);
            lab.settle();
        }
    }
}

/// Such edits stay when git goes to another commit, so the next branch would get them.
#[test]
fn an_edit_in_a_submodule_is_work_even_if_git_was_told_not_to_look_at_it() {
    for mark in ["--assume-unchanged", "--skip-worktree"] {
        let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        let top = lab.checkout("x");
        lab.git_in(&top.join("lib"), &["update-index", mark, "lib.txt"]);
        write(&top, &[("lib/lib.txt", "mine\n")]);
        lab.agentree(&["rm", "x"]);
        let other = lab.checkout("y").join("lib/lib.txt");
        assert_eq!((read(other), read(top.join("lib/lib.txt"))), ("1\n".into(), "mine\n".into()), "{mark}");
    }
}

/// Git has put the edit away until the end of the rebase.
#[test]
fn an_unfinished_rebase_in_a_submodule_is_work() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let top = lab.checkout("x");
    let lib = top.join("lib");
    lab.git_in(&lib, &["commit", "-q", "--allow-empty", "-m", "work in the submodule"]);
    lab.commit_in(&top, "use it");
    write(&lib, &[("lib.txt", "mine\n")]);
    let rebase = ["-c", "rebase.autoStash=true", "rebase", "--exec", "false", "--keep-empty", "HEAD~1"];
    assert_ne!(say(lab.command("git", &lib).args(rebase)).code, 0);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "the test proves nothing");
    let said = lab.agentree(&["rm", "x"]).err;
    assert!(said.contains("an unfinished rebase in lib"), "{said}");
}

/// Git has settings for what it says about submodules and new files, and a library can have some for those in it.
#[test]
fn work_in_submodules_is_seen_whatever_the_settings_say() {
    let (_inner, library, lab) = nested();
    library.git(&["config", "--file", ".gitmodules", "submodule.deep/inner.ignore", "all"]);
    library.commit("ignore changes");
    lab.git_in(&lab.main.join("lib"), &["pull", "-q"]);
    lab.commit("newer library");
    lab.git(&["config", "--global", "diff.ignoreSubmodules", "all"]);
    lab.git(&["config", "--global", "status.showUntrackedFiles", "no"]);
    for file in ["lib/lib.txt", "lib/new.txt", "lib/deep/inner/inner.txt", "lib/deep/inner/new.txt"] {
        let top = lab.checkout("x");
        write(&top, &[(file, "mine\n")]);
        let said = lab.agentree(&["rm", "x"]).err;
        assert!(said.contains("1 uncommitted file"), "{file}: {said}");
        lab.agentree(&["rm", "--purge", top.to_str().unwrap()]);
    }
}

#[test]
fn an_edit_in_a_submodule_of_a_free_checkout_is_seen_whatever_the_settings_say() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    lab.git(&["config", "--file", ".gitmodules", "submodule.lib.ignore", "all"]);
    lab.commit("ignore changes in the library");
    lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let free = lab.slots()[0]["path"].as_str().unwrap().to_owned();
    write(free.as_ref(), &[("lib/lib.txt", "mine\n")]);
    let other = lab.checkout("y").join("lib/lib.txt");
    assert_eq!((read(other), read(format!("{free}/lib/lib.txt"))), ("1\n".into(), "mine\n".into()));
}

/// Its commits are nowhere else.
#[test]
fn a_checkout_stays_if_somebody_has_made_a_submodule_from_a_clone_there() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let (top, url) = (lab.checkout("x"), library.main.to_str().unwrap());
    lab.git_in(&top, &["clone", "-q", url, "own"]);
    write(&top, &[("own/lib.txt", "2\n")]);
    lab.commit_in(&top.join("own"), "work in the clone");
    lab.git_in(&top, &["submodule", "--quiet", "add", url, "own"]);
    lab.commit_in(&top, "use it");
    let said = lab.agentree(&["rm", "x"]).err;
    assert!(said.contains("a repository in own") && top.join("own/.git").is_dir(), "{said}");
    assert_eq!(lab.checkout("x"), top);
}

/// Git finds no changes, because the commit is the right one.
#[test]
fn a_checkout_stays_if_somebody_has_put_a_repository_in_the_place_of_a_submodule() {
    let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let (url, other) = (library.main.to_str().unwrap(), lab.root().join("other"));
    lab.git(&["clone", "-q", url, other.to_str().unwrap()]);
    lab.git(&["submodule", "--quiet", "deinit", "lib"]);
    lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let free = lab.slots()[0]["path"].as_str().unwrap().to_owned();
    lab.git_in(free.as_ref(), &["clone", "-q", url, "lib"]);
    let top = lab.checkout("y");
    assert!(names_in(&top.join("lib")).is_empty() && Path::new(&free).join("lib/.git").is_dir());

    lab.git_in(&other, &["worktree", "add", "-q", "--detach", top.join("lib").to_str().unwrap()]);
    let said = lab.agentree(&["rm", "y"]).err;
    assert!(said.contains("a repository in lib"), "{said}");
}

/// Nothing is checked out from it, so git finds no changes.
#[test]
fn a_repository_that_somebody_has_put_in_the_place_of_a_submodule_is_not_deleted() {
    for is_elsewhere in [true, false] {
        let (library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
        let (top, elsewhere) = (lab.checkout("x"), lab.root().join("elsewhere"));
        delete(&top.join("lib"));
        let mut clone = vec!["clone", "-q", "--no-checkout", library.main.to_str().unwrap(), "lib"];
        if is_elsewhere {
            clone.extend(["--separate-git-dir", elsewhere.to_str().unwrap()]);
        }
        lab.git_in(&top, &clone);
        lab.agentree(&["rm", "x"]);
        lab.settle();
        assert_eq!(read(lab.checkout("y").join("lib/lib.txt")), "1\n");
        let repository = if is_elsewhere { elsewhere } else { top.join("lib/.git") };
        assert!(repository.join("HEAD").exists(), "elsewhere: {is_elsewhere}");
    }
}

#[test]
fn build_results_in_a_submodule_are_left_out_if_it_has_other_files() {
    let files = [(".gitignore", "dist\n"), ("package.json", "{}"), ("lib.ts", "1\n")];
    let (library, lab) = Lab::with_submodule(&files);
    with_newer_library(&library, &lab, "lib.ts");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&lab.main, &[("lib/dist/lib.js", "of version 1\n")]);
    let results = |branch: &str| names_in(&lab.checkout(branch).join("lib/dist"));
    assert_eq!((results("same"), results("newer")), (vec!["lib.js".to_owned()], Vec::new()));
    write(&lab.main, &[("lib/lib.ts", "edited\n"), ("lib/dist/lib.js", "of the edited version\n")]);
    assert_eq!(results("also-the-same"), [""; 0]);
}

/// The package takes the file by its path. Nothing in the project names the library.
#[test]
fn what_was_built_elsewhere_with_files_of_a_submodule_is_left_out_if_it_has_other_files() {
    let (library, lab) = Lab::with_submodule(&[("package.json", r#"{"name": "shared"}"#), ("shared.js", "1\n")]);
    let packages = [("package.json", r#"{"workspaces": ["packages/*"]}"#), ("packages/web/package.json", "{}")];
    write(&lab.main, &packages);
    write(&lab.main, &[(".gitignore", "dist\n")]);
    lab.commit("a package");
    with_newer_library(&library, &lab, "shared.js");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&lab.main, &[("packages/web/dist/web.js", "with version 1\n")]);
    let results = |branch: &str| names_in(&lab.checkout(branch).join("packages/web/dist"));
    assert_eq!((results("same"), results("newer")), (vec!["web.js".to_owned()], Vec::new()));
}

/// Make looks only at times. The main checkout is built after the other version was written in the used one.
#[test]
fn objects_of_the_main_checkout_do_not_look_newer_than_other_sources_in_a_submodule() {
    let (library, lab) = Lab::with_submodule(&[("price.c", "100\n"), ("same.c", "1\n")]);
    write(&lab.main, &[(".gitignore", "objects\n")]);
    lab.commit("rules");
    with_newer_library(&library, &lab, "price.c");
    lab.git(&["branch", "again", "newer"]);
    lab.checkout("newer");
    lab.agentree(&["rm", "newer"]);
    lab.settle();
    write(&lab.main, &[("objects/price.o", "100\n"), ("objects/same.o", "1\n")]);
    let said = lab.agentree(&["new", "again"]);
    let top = PathBuf::from(said.out.trim_end());
    assert_eq!(lab.slots().len(), 1, "{}{:#?}", said.err, lab.slots());
    let time = |path: &str| std::fs::metadata(top.join(path)).unwrap().modified().unwrap();
    assert!(time("lib/price.c") > time("objects/price.o"));
    assert!(time("lib/same.c") < time("objects/same.o"));
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

/// The one of the main checkout is older than what was built from another version of it.
#[test]
fn a_submodule_that_comes_back_looks_newer_than_what_was_built_before() {
    let (library, lab) = Lab::with_submodule(&[("price.c", "100\n")]);
    write(&lab.main, &[(".gitignore", "*.o\n")]);
    lab.commit("rules");
    with_newer_library(&library, &lab, "price.c");
    lab.git(&["switch", "-q", "-c", "without"]);
    lab.git(&["rm", "-q", "--cached", "lib"]);
    lab.git(&["commit", "-q", "-m", "without the library"]);
    lab.git(&["switch", "-q", "-f", "main"]);
    write(&lab.checkout("newer"), &[("price.o", "2\n")]);
    for (last, next) in [("newer", "without"), ("without", "x")] {
        lab.agentree(&["rm", last]);
        lab.settle();
        lab.checkout(next);
    }
    let top = lab.checkout("x");
    assert_eq!((lab.slots().len(), read(top.join("lib/price.c"))), (1, "100\n".into()));
    let time = |path: &str| std::fs::metadata(top.join(path)).unwrap().modified().unwrap();
    assert!(time("lib/price.c") > time("price.o"));
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
}

/// Cargo builds a library of another language again if any file or directory in it is newer than before.
#[test]
fn nothing_in_a_submodule_looks_newer_than_what_was_built_from_it() {
    let (_inner, _library, lab) = nested();
    write(&lab.main, &[(".gitignore", "target\n")]);
    lab.commit("rules");
    write(&lab.main, &[("target/.rustc_info.json", "{}")]);
    let time = |path: &Path| path.symlink_metadata().unwrap().modified().unwrap();
    let built = time(&lab.main.join("target/.rustc_info.json"));
    let verify = |branch: &str| {
        let top = lab.checkout(branch);
        for path in ["lib", "lib/.git", "lib/deep", "lib/deep/inner", "lib/deep/inner/.git", "lib/deep/inner/inner.txt"]
        {
            assert!(time(&top.join(path)) < built, "{path} in {branch}");
        }
    };
    verify("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    verify("y");
    assert_eq!(lab.slots().len(), 1);
}

/// Git deletes the repository of the submodule together with the checkout.
#[test]
fn commands_in_a_submodule_are_about_the_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let place = lab.checkout("x").join("lib");
    let variables = lab.agentree_in(&place, &["env"]).out;
    assert!(variables.contains("AGENTREE_PORT="), "{variables}");
    assert_eq!((lab.agentree_in(&place, &["new", "y"]).code, lab.slots().len()), (0, 2));
}

#[test]
fn settings_in_a_submodule_are_adapted_to_the_checkout() {
    let files = [(".gitignore", ".env\n"), ("package.json", r#"{"scripts": {"dev": "next dev"}}"#)];
    let (_library, lab) = Lab::with_submodule(&files);
    write(&lab.main, &[("lib/.env", "PORT=3000\nURL=http://localhost:3000\n")]);
    let port = &lab.checkout("x").join("lib/.env");
    let base = lab.slots()[0]["base_port"].clone();
    assert_eq!(read(port), format!("PORT={base}\nURL=http://localhost:{base}\n"));
}

#[test]
fn a_workspace_in_a_submodule_gets_a_build_directory_of_its_own_as_well() {
    let (_library, lab) = Lab::with_submodule(&[("Cargo.toml", "[workspace]\n"), ("Cargo.lock", "")]);
    write(lab.root(), &[(".cargo/config.toml", "[build]\ntarget-dir = \"shared\"\n")]);
    let check = |branch: &str, workspace: &str| {
        let top = lab.checkout(branch);
        let own = top.join(workspace).join("target");
        write(&own, &[("debug/app", "")]);
        let variables = lab.agentree_in(&top, &["env"]).out;
        assert!(variables.contains(&*own.to_string_lossy()), "{variables}");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "");
    };
    check("x", "lib");
    write(&lab.main, &[("server/Cargo.toml", "[workspace]\n"), ("server/Cargo.lock", "")]);
    lab.commit("one of the project");
    check("y", "server");
}
