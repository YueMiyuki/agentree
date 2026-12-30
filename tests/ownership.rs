//! Whose checkouts, ports and databases are they after the repository was moved or copied, or if there is more than one
//! register of ports?

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, copy_dir, line, names_in, read, rename, say, write};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The repository `shop` in the directory `code`, in which its checkouts are made as well. Its database is a file in
/// the directory `server`, so it stays where it is when they are moved.
struct Place {
    lab: Lab,
    /// Contains all of these directories.
    top: PathBuf,
}

impl Place {
    fn new() -> Self {
        Self::with("")
    }

    fn with(settings: &str) -> Self {
        let mut lab = Lab::new(&[(".gitignore", ".env\n"), ("a.txt", "one\n")]);
        let top = lab.root().to_path_buf();
        write(&top, &[("server/shop_dev", "seed\n"), ("code/notes.txt", "")]);
        let [_, _, create] =
            line("cp SERVER/shop_dev SERVER/$AGENTREE_DB", r"copy SERVER\shop_dev SERVER\%AGENTREE_DB%");
        let [_, _, drop] = line("rm SERVER/$AGENTREE_DB", r"del SERVER\%AGENTREE_DB%");
        let text = format!("{settings}\n[[database]]\nname = \"shop_dev\"\ncreate = '{create}'\ndrop = '{drop}'\n");
        let text = text.replace("SERVER", top.join("server").to_str().unwrap());
        write(&lab.main, &[("agentree.toml", &text), (".env", "PORT=3000\nDB=shop_dev\n")]);
        lab.commit("settings");
        rename(&lab.main, &top.join("code/shop"));
        lab.main = top.join("code/shop");
        Self { lab, top }
    }

    /// Goes on with the repository in another directory.
    fn go_to(&mut self, dir: &str) {
        self.lab.main = self.top.join(dir).join("shop");
    }

    /// Renames a directory with a repository and its checkouts, and goes on there.
    fn move_dir(&mut self, from: &str, to: &str) {
        self.go_to(from);
        self.lab.settle();
        rename(&self.top.join(from), &self.top.join(to));
        self.go_to(to);
    }

    /// Goes on in a copy of the repository and its checkouts that cannot see the original, as if that were on a volume
    /// which is not mounted.
    fn go_to_copy(&mut self) {
        self.lab.settle();
        copy_dir(&self.top.join("code"), &self.top.join("copy"));
        rename(&self.top.join("code"), &self.top.join("away"));
        self.go_to("copy");
    }

    /// Goes on in a copy of the main checkout alone, after the original was renamed.
    fn go_to_backup(&mut self, renamed: &str) {
        self.lab.settle();
        write(&self.top, &[("backup/notes.txt", "")]);
        copy_dir(&self.lab.main, &self.top.join("backup/shop"));
        rename(&self.lab.main, &self.top.join(renamed));
        self.go_to("backup");
    }

    /// Adds the submodule `lib`.
    fn add_submodule(&self) {
        let library = Lab::new(&[("lib.txt", "1\n")]);
        std::fs::write(self.top.join("gitconfig"), "[protocol \"file\"]\n\tallow = always\n").unwrap();
        self.lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "lib"]);
        self.lab.commit("submodule");
    }

    /// The branch and the changes in a checkout.
    fn status(&self, checkout: &str) -> String {
        self.lab.git_in(&self.top.join(checkout), &["status", "--short", "--branch"])
    }

    /// Runs agentree in the main checkout as in a container, which has a register of its own.
    fn agentree_in_container(&self, args: &[&str]) -> Said {
        let mut command = self.lab.command(env!("CARGO_BIN_EXE_agentree"), &self.lab.main);
        say(command.env("AGENTREE_HOME", self.top.join("home of the container")).args(args))
    }

    /// Lets somebody else have a block of ports, as if the register had got lost. Returns the entry.
    fn give_away(&self, port: &str) -> PathBuf {
        let entry = self.top.join("home/ports").join(port);
        assert!(entry.exists(), "{}", entry.display());
        std::fs::write(&entry, self.top.join("server/shop_dev").to_str().unwrap()).unwrap();
        entry
    }
}

/// Changes the time that no program can choose, and nothing else.
fn change_time(file: &Path) {
    std::fs::set_permissions(file, std::fs::metadata(file).unwrap().permissions()).unwrap();
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
}

fn value(checkout: &Path, name: &str) -> String {
    let text = read(checkout.join(".env"));
    let found = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
    found.unwrap_or_else(|| panic!("no {name} in {text}")).to_owned()
}

// Copies

#[test]
fn a_copy_and_the_original_have_ports_and_databases_of_their_own() {
    let mut place = Place::new();
    let old = place.lab.checkout("x");
    let [port, database] = ["PORT", "DB"].map(|name| value(&old, name));
    std::fs::write(place.top.join("server").join(&database), "TYPED IN BY HAND").unwrap();
    place.go_to_copy();
    let said = place.lab.agentree(&["new", "x"]);
    let copied = place.top.join("copy/shop-1");
    assert_eq!(Path::new(said.out.trim_end()), copied);
    assert!(said.err.contains(&format!("those from before are still there: {database}")), "{}", said.err);
    assert!(value(&copied, "PORT") != port && value(&copied, "DB") != database);
    std::fs::write(place.top.join("server").join(value(&copied, "DB")), "TYPED IN AS WELL").unwrap();

    rename(&place.top.join("away"), &place.top.join("code"));
    place.go_to("code");
    assert_eq!(place.lab.checkout("x"), old);
    assert_eq!(["PORT", "DB"].map(|name| value(&old, name)), [port, database.clone()]);
    place.go_to("copy");
    place.lab.agentree(&["rm", "--purge", "x"]);
    place.lab.settle();
    assert_eq!(names_in(&place.top.join("server")), ["shop_dev", &*database]);
    assert_eq!(read(place.top.join("server").join(database)), "TYPED IN BY HAND");
}

/// Somebody may work there at this moment.
#[test]
fn a_copied_checkout_stays_as_it_is_until_somebody_sets_it_up() {
    let mut place = Place::new();
    let settings = read(place.lab.checkout("x").join(".env"));
    place.go_to_copy();
    let (said, copied) = (place.lab.agentree(&["ls"]), place.top.join("copy/shop-1"));
    assert!(said.err.contains("agentree new") && said.err.contains(": x\n"), "{}", said.err);
    assert!(said.out.contains("agentree new x"), "{}", said.out);
    assert_eq!(read(copied.join(".env")), settings);
    assert!(place.lab.list()[0]["ports"].is_null());
    for (command, code) in [("url", 1), ("env", 0)] {
        let said = place.lab.agentree_in(&copied, &[command]);
        assert!(said.code == code && said.err.contains("agentree new shop-1"), "{}{}", said.out, said.err);
        assert_eq!(said.out, "");
    }
}

/// Its settings lead to the original, but it is we who have written them.
#[test]
fn a_copied_checkout_can_be_given_back_before_somebody_sets_it_up() {
    let mut place = Place::new();
    let database = value(&place.lab.checkout("x"), "DB");
    place.lab.git(&["worktree", "add", "-q", "../mine"]);
    place.lab.agentree(&["adopt", "../mine"]);
    place.go_to_copy();
    let said = place.lab.agentree(&["rm", "x", "mine"]).err;
    place.lab.settle();
    assert_eq!(read(place.top.join("copy/mine/.env")), read(place.lab.main.join(".env")), "{said}");
    assert!(!place.lab.main.join(".git/agentree/kept").exists(), "{said}");
    assert!(place.top.join("server").join(database).exists(), "{said}");
}

#[test]
fn a_copied_checkout_can_be_given_back_although_the_original_was_used_in_a_container() {
    let mut place = Place::new();
    place.lab.checkout("x");
    place.lab.settle();
    let mut slot = place.lab.slots().remove(0);
    let container = json!({ "machine": "linux", "boot": "b", "space": "s" });
    slot["lease"]["places"].as_array_mut().unwrap().push(container);
    write(&place.lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    place.go_to_copy();
    place.lab.checkout("x");
    place.lab.agentree(&["rm", "x"]);
}

/// The original goes on in its new place, and the checkouts of the backup lead to the backup.
#[test]
fn a_backup_in_the_old_place_of_a_repository_leaves_its_databases_alone() {
    for (copied, copy, moved, is_used_there) in [
        ("code", "backup", "work", true),
        ("code/shop", "backup", "code/store", true),
        ("code", "backup", "work", false),
    ] {
        let mut place = Place::new();
        let database = value(&place.lab.checkout("x"), "DB");
        place.lab.settle();
        let [copied, copy, moved] = [copied, copy, moved].map(|dir| place.top.join(dir));
        copy_dir(&copied, &copy);
        rename(&copied, &moved);
        let original = if copied.ends_with("shop") { moved } else { moved.join("shop") };
        let backup = std::mem::replace(&mut place.lab.main, original.clone());
        if is_used_there {
            place.lab.agentree(&["ls"]);
        }
        rename(&copy, &copied);
        for args in [&["ls"][..], &["rm", "--purge", "x"]] {
            place.lab.agentree_in(&backup, args);
        }
        place.lab.main = backup;
        place.lab.settle();
        assert!(place.top.join("server").join(&database).exists(), "{}", copied.display());
        place.lab.main = original;
        assert_eq!(value(&place.lab.checkout("x"), "DB"), database);
    }
}

/// Everything was moved before, so also the copied checkouts lead to the repository by relative paths.
#[test]
fn a_session_in_a_copied_checkout_learns_of_its_own_ports_and_databases() {
    for is_in_sight in [true, false] {
        let mut place = Place::new();
        let [port, database] = {
            let top = place.lab.checkout("x");
            ["PORT", "DB"].map(|name| value(&top, name))
        };
        place.move_dir("code", "work");
        place.lab.agentree(&["ls"]);
        copy_dir(&place.top.join("work"), &place.top.join("copy"));
        if !is_in_sight {
            rename(&place.top.join("work"), &place.top.join("away"));
        }
        place.go_to("copy");
        let copied = place.top.join("copy/shop-1");
        let context = place.lab.hook("SessionStart", &copied, &[]);
        let [new_port, new_database] = ["PORT", "DB"].map(|name| value(&copied, name));
        assert!(new_port != port && new_database != database, "{context}");
        assert!(context.contains(&format!("{new_port} to ")) && context.contains(&new_database), "{context}");
    }
}

#[test]
fn a_copy_is_recognized_although_a_container_was_the_last_to_use_the_original() {
    let mut place = Place::new();
    let database = value(&place.lab.checkout("x"), "DB");
    place.move_dir("code", "workspaces");
    let said = place.agentree_in_container(&["ls"]);
    assert!(said.out.contains("x "), "{}{}", said.out, said.err);
    place.move_dir("workspaces", "code");
    place.go_to_copy();
    assert_ne!(value(&place.lab.checkout("x"), "DB"), database);
}

/// Here, the container has only the main checkout, and in another place than the host.
#[test]
fn checkouts_that_a_container_did_not_see_are_found_in_a_copy() {
    let mut place = Place::with("dir = \"../../trees\"");
    write(&place.lab.checkout("x"), &[("plan.md", "")]);
    write(&place.top, &[("container/notes.txt", ""), ("whole/notes.txt", "")]);
    place.move_dir("code", "container/code");
    rename(&place.top.join("trees"), &place.top.join("hidden"));
    place.agentree_in_container(&["ls"]);
    rename(&place.top.join("hidden"), &place.top.join("trees"));
    place.move_dir("container/code", "code");
    for dir in ["code", "trees"] {
        copy_dir(&place.top.join(dir), &place.top.join("whole").join(dir));
    }
    place.go_to("whole/code");
    assert_eq!(place.lab.checkout("x"), place.top.join("whole/trees/shop-1"));
    for dir in ["trees", "whole/trees"] {
        assert_eq!(place.status(&format!("{dir}/shop-1")), "## x\n?? plan.md");
    }
}

#[test]
fn a_copy_is_recognized_although_the_register_got_lost_before() {
    let mut place = Place::new();
    let database = value(&place.lab.checkout("x"), "DB");
    place.lab.settle();
    rename(&place.top.join("home"), &place.top.join("lost"));
    place.lab.agentree(&["ls"]);
    place.go_to_copy();
    assert_ne!(value(&place.lab.checkout("x"), "DB"), database);
}

/// Its new database needs the migrations of the branch, for example.
#[test]
fn a_copied_checkout_is_set_up_once_more() {
    let mut place = Place::with("setup = 'echo done>>steps.txt'");
    place.lab.checkout("x");
    place.go_to_copy();
    assert_eq!(read(place.lab.checkout("x").join("steps.txt")).lines().count(), 2);
}

/// Git leads from there to the original as long as nobody has used the copy itself.
#[test]
fn whoever_stands_in_a_copied_checkout_is_sent_to_the_copied_main_checkout() {
    let mut place = Place::new();
    place.lab.checkout("x");
    place.lab.settle();
    let (before, copied) = (place.lab.slots(), place.top.join("copy/shop-1"));
    copy_dir(&place.top.join("code"), &place.top.join("copy"));
    let said = place.lab.agentree_in(&copied, &["new", "y"]);
    assert!(said.code == 1 && said.err.contains("run there first: agentree ls"), "{}", said.err);
    assert_eq!(place.lab.slots(), before);
    place.go_to("copy");
    place.lab.agentree(&["ls"]);
    let said = place.lab.agentree_in(&copied, &["new", "y"]);
    assert_eq!(Path::new(said.out.trim_end()), place.top.join("copy/shop-2"), "{}", said.err);
}

/// Git itself makes them lead to each other, but knows nothing of databases.
#[test]
fn a_copied_checkout_that_somebody_has_repaired_has_a_database_of_its_own() {
    let mut place = Place::new();
    let database = value(&place.lab.checkout("x"), "DB");
    place.go_to_copy();
    place.lab.git(&["worktree", "repair", "../shop-1"]);
    assert_ne!(value(&place.lab.checkout("x"), "DB"), database);
}

#[test]
fn a_copy_keeps_what_was_staged_and_committed_in_its_checkouts() {
    for are_copied in [true, false] {
        let mut place = Place::new();
        let [x, d] = ["x", "d"].map(|branch| place.lab.checkout(branch));
        write(&x, &[("plan.md", "one\n")]);
        place.lab.git_in(&x, &["add", "plan.md"]);
        write(&x, &[("plan.md", "two\n")]);
        place.lab.git_in(&d, &["switch", "-q", "--detach"]);
        place.lab.git_in(&d, &["commit", "-q", "--allow-empty", "-m", "on no branch"]);
        place.lab.settle();
        let of_original =
            || ["code/shop-1/.git", "code/shop/.git/worktrees/shop-1/gitdir"].map(|file| place.top.join(file));
        let [before, ..] = [of_original().map(read)];
        if are_copied {
            copy_dir(&place.top.join("code"), &place.top.join("copy"));
        } else {
            write(&place.top, &[("copy/notes.txt", "")]);
            copy_dir(&place.top.join("code/shop"), &place.top.join("copy/shop"));
        }
        assert_eq!(of_original().map(read), before);
        place.go_to("copy");
        let said = place.lab.agentree(&["ls"]);
        assert_eq!(place.lab.git(&["fsck", "--unreachable", "--no-reflogs"]), "", "{}", said.err);
        assert_eq!(said.err.contains("the checkouts of these branches were not copied: x, d"), !are_copied);
        assert_eq!(place.status("code/shop-1"), "## x\nAM plan.md");
        if are_copied {
            assert_eq!(place.status("copy/shop-1"), "## x\nAM plan.md");
            place.lab.git_in(&place.top.join("copy/shop-1"), &["commit", "-q", "-m", "plan"]);
            assert_eq!(place.status("code/shop-1"), "## x\nAM plan.md");
        }
    }
}

/// Here, something is in the way when it comes to the second one, which was not copied.
#[test]
fn a_copy_that_was_interrupted_goes_on_with_all_checkouts() {
    let mut place = Place::new();
    let databases = ["x", "y", "z"].map(|branch| {
        let top = place.lab.checkout(branch);
        write(&top, &[("plan.md", branch)]);
        value(&top, "DB")
    });
    place.go_to_copy();
    rename(&place.top.join("copy/shop-2"), &place.top.join("not copied"));
    let entry = place.lab.main.join(".git/worktrees/shop-2");
    rename(&entry.join("gitdir"), &entry.join("aside"));
    std::fs::create_dir(entry.join("gitdir")).unwrap();
    assert_ne!(place.lab.agentree_in(&place.lab.main, &["ls"]).code, 0);
    std::fs::remove_dir(entry.join("gitdir")).unwrap();
    for (branch, name) in [("x", "shop-1"), ("z", "shop-3")] {
        let top = place.lab.checkout(branch);
        assert_eq!((&top, &*read(top.join("plan.md"))), (&place.top.join("copy").join(name), branch));
        assert!(!databases.contains(&value(&top, "DB")));
        assert_eq!(place.status(&format!("copy/{name}")), format!("## {branch}\n?? plan.md"));
    }
    assert!(!databases.contains(&value(&place.lab.checkout("y"), "DB")));
}

/// The index of one was cut off, as after a power failure, and nobody may write to the other one.
#[cfg(unix)]
#[test]
fn a_damaged_checkout_does_not_keep_a_copy_from_the_others() {
    for is_in_sight in [true, false] {
        let mut place = Place::new();
        for branch in ["x", "y", "z"] {
            place.lab.checkout(branch);
        }
        place.go_to_copy();
        if is_in_sight {
            rename(&place.top.join("away"), &place.top.join("code"));
        }
        std::fs::write(place.lab.main.join(".git/worktrees/shop-2/index"), "DIRC").unwrap();
        set_mode(&place.top.join("copy/shop-3"), 0o555);
        let said = place.lab.agentree_in(&place.lab.main, &["ls"]);
        let [entered, damaged, closed] =
            ["x", "y", "z"].map(|branch| place.lab.agentree_in(&place.lab.main, &["new", branch]));
        let listed = place.lab.agentree_in(&place.lab.main, &["ls"]).out;
        set_mode(&place.top.join("copy/shop-3"), 0o755);
        assert!(said.code == 0 && said.err.contains("copy/shop-3"), "{}", said.err);
        assert_eq!(Path::new(entered.out.trim_end()), place.top.join("copy/shop-1"), "{}", entered.err);
        assert!(damaged.code == 1 && damaged.err.contains("shop-2/index"), "{}", damaged.err);
        assert!(closed.code == 1 && closed.err.contains("cannot write"), "{}", closed.err);
        assert!(listed.contains("agentree new z"), "{listed}");
        assert_eq!(place.lab.checkout("z"), place.top.join("copy/shop-3"), "it can be written again");
        assert_eq!(place.status("copy/shop-3"), "## z");
    }
}

#[test]
fn a_copy_keeps_commits_in_the_submodules_of_its_checkouts() {
    let mut place = Place::new();
    place.add_submodule();
    let lib = place.lab.checkout("x").join("lib");
    place.lab.git_in(&lib, &["commit", "-q", "--allow-empty", "-m", "fix"]);
    let commit = place.lab.git_in(&lib, &["rev-parse", "HEAD"]);
    place.lab.settle();
    copy_dir(&place.top.join("code"), &place.top.join("copy"));
    place.go_to("copy");
    place.lab.agentree(&["ls"]);
    rename(&place.top.join("code"), &place.top.join("away"));
    assert_eq!(place.lab.git_in(&place.top.join("copy/shop-1/lib"), &["rev-parse", "HEAD"]), commit);
}

#[test]
fn work_from_a_checkout_that_was_given_up_comes_back_in_a_copy_as_well() {
    let mut place = Place::new();
    write(&place.lab.checkout("x"), &[("plan.md", "")]);
    place.lab.agentree(&["rm", "x"]);
    place.go_to_copy();
    rename(&place.top.join("away"), &place.top.join("code"));
    for dir in ["copy", "code"] {
        place.go_to(dir);
        assert_eq!(place.lab.checkout("x"), place.top.join(dir).join("shop-1"));
        assert_eq!(place.status(&format!("{dir}/shop-1")), "## x\n?? plan.md");
    }
}

/// Nobody has written our settings by hand.
#[test]
fn nothing_is_kept_from_a_free_checkout_that_was_copied() {
    let mut place = Place::new();
    place.lab.checkout("x");
    place.lab.agentree(&["rm", "x"]);
    place.go_to_copy();
    let said = place.lab.agentree(&["new", "y"]);
    assert!(said.code == 0 && !said.err.contains("files from an earlier checkout"), "{}", said.err);
    assert_eq!(names_in(&place.top.join("copy")).len(), 3, "it was used again");
}

/// Otherwise, whoever works in the copy would change the original.
#[cfg(unix)]
#[test]
fn a_copied_checkout_that_is_set_up_shares_the_files_of_the_copy() {
    let mut place = Place::with("[files]\nshare = [\".turbo/cache\", \"old\"]");
    let rules = ".env\n.turbo\nold\nown\n";
    write(&place.lab.main, &[(".gitignore", rules), (".turbo/cache/a", ""), ("old/a", ""), ("data/a", "")]);
    place.lab.commit("rules");
    // Somebody has made one more.
    common::link(&place.lab.main.join("data"), &place.lab.checkout("x").join("own"));
    place.go_to_copy();
    common::delete(&place.lab.main.join("old"));
    let said = place.lab.agentree(&["new", "x"]);
    let target = |path: &str| std::fs::read_link(place.top.join("copy/shop-1").join(path)).unwrap();
    assert_eq!([".turbo/cache", "own"].map(target), [".turbo/cache", "data"].map(|path| place.lab.main.join(path)));
    assert_eq!(target("old"), place.top.join("code/shop/old"));
    assert!(said.err.contains("delete the link: old\n"), "{}", said.err);
}

/// The next branch would write there. Git does not name what is in a directory that it ignores as a whole.
#[cfg(unix)]
#[test]
fn a_free_checkout_that_was_copied_does_not_lead_to_what_the_original_has_shared() {
    let mut place = Place::with("[files]\nshare = [\".turbo/cache\"]");
    write(&place.lab.main, &[(".gitignore", ".env\n.turbo\n"), (".turbo/cache/a", "")]);
    place.lab.commit("rules");
    assert!(place.lab.checkout("x").join(".turbo/cache").is_symlink());
    place.lab.agentree(&["rm", "x"]);
    place.go_to_copy();
    write(&place.lab.main, &[("agentree.toml", "")]);
    assert!(!place.lab.checkout("y").join(".turbo/cache").is_symlink());
}

/// Root in a container writes files that only root can read.
#[cfg(unix)]
#[test]
fn checkouts_of_another_user_are_not_taken_for_none() {
    let place = Place::new();
    let top = place.lab.checkout("x");
    let file = place.lab.main.join(".git/agentree/slots/shop-1.json");
    set_mode(&file, 0o0);
    for args in [&["ls"][..], &["new", "y"], &["rm", "x"]] {
        let said = place.lab.agentree_in(&place.lab.main, args);
        let git_dir = place.lab.main.join(".git");
        let advice = format!("sudo chown -R \"$(id -u)\" {} {}\n", top.display(), git_dir.display());
        assert!(said.code == 1 && said.err.contains(&advice), "{args:?}: {}{}", said.out, said.err);
    }
}

/// Its volume is not mounted, somebody has renamed it, or it is in another place where nobody has used it yet.
#[test]
fn a_copy_leaves_checkouts_to_an_original_that_it_does_not_find() {
    for (hidden, has_mount_point) in [("volume", true), ("code/store", false), ("elsewhere", false)] {
        let mut place = Place::new();
        let top = place.lab.checkout("x");
        let before = [".git", ".env"].map(|name| read(top.join(name)));
        place.go_to_backup(hidden);
        let (hidden, mount_point) = (place.top.join(hidden), place.top.join("code/shop"));
        if has_mount_point {
            std::fs::create_dir(&mount_point).unwrap();
        }
        place.lab.agentree(&["ls"]);
        assert_eq!([".git", ".env"].map(|name| read(top.join(name))), before);
        place.lab.main = hidden.clone();
        if has_mount_point {
            std::fs::remove_dir(&mount_point).unwrap();
            rename(&hidden, &mount_point);
            place.lab.main = mount_point;
        }
        assert_eq!((place.lab.checkout("x"), read(top.join(".env"))), (top, before[1].clone()));
    }
}

/// This is what a move to another volume does if they were not moved along. Nobody but the user knows that the original
/// is gone for good.
#[test]
fn checkouts_go_on_with_a_copy_when_somebody_says_so() {
    for has_another in [false, true] {
        let mut place = Place::new();
        place.add_submodule();
        let top = place.lab.checkout("x");
        write(&top, &[("plan.md", "")]);
        let database = value(&top, "DB");
        place.go_to_backup("deleted");
        let way = format!("worktree repair {}", top.display());
        // Nobody sees what the first command says if it is that of a hook.
        for _ in 0..2 {
            let said = place.lab.agentree(&["ls"]).out;
            assert!(said.contains(&way), "{said}");
        }
        if has_another {
            let said = place.lab.agentree(&["new", "x"]);
            assert!(said.err.contains(&way) && Path::new(said.out.trim_end()) != top, "{}", said.err);
        }
        place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
        let said = place.lab.agentree_in(&top, &["adopt"]);
        assert!(said.code == 0 && said.err.contains(&format!("still there: {database}")), "{}", said.err);
        assert_ne!(value(&top, "DB"), database, "there may be more copies");
        let branch = if has_another { "HEAD (no branch)" } else { "x" };
        assert_eq!(place.status("code/shop-1"), format!("## {branch}\n?? plan.md"));
        assert_eq!(place.lab.checkout("x") == top, !has_another);
        place.lab.git_in(&top.join("lib"), &["status"]);
    }
}

/// It was not there when agentree has looked for it after the move.
#[test]
fn submodules_work_in_a_checkout_that_is_adopted_after_git_has_repaired_it() {
    let mut place = Place::with("dir = \"../../trees\"");
    place.add_submodule();
    let top = place.lab.checkout("x");
    let (trees, hidden) = (place.top.join("trees"), place.top.join("hidden"));
    place.move_dir("code", "new");
    rename(&trees, &hidden);
    place.lab.agentree(&["ls"]);
    rename(&hidden, &trees);
    place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
    place.lab.agentree(&["adopt", top.to_str().unwrap()]);
    place.lab.git_in(&top.join("lib"), &["status"]);
}

/// Somebody has told git to write relative links, for example because a container sees the project somewhere else.
#[test]
fn a_worktree_that_is_in_order_keeps_its_links_when_it_is_adopted() {
    let place = Place::new();
    place.lab.git(&["-c", "worktree.useRelativePaths=true", "worktree", "add", "-q", "../mine"]);
    let link = place.lab.main.join(".git/worktrees/mine/gitdir");
    let before = read(&link);
    place.lab.agentree(&["adopt", "../mine"]);
    assert_eq!(read(link), before);
}

#[test]
fn a_submodule_with_settings_that_we_cannot_read_does_not_keep_its_worktree_from_being_adopted() {
    let place = Place::new();
    place.add_submodule();
    place.lab.git(&["worktree", "add", "-q", "../mine"]);
    place.lab.agentree(&["adopt", "../mine"]);
    let settings = place.lab.main.join(".git/worktrees/mine/modules/lib/config");
    // Git does not ask for UTF-8.
    let text = [&std::fs::read(&settings).unwrap()[..], b"[user]\n\tname = J\xf6rg\n"].concat();
    std::fs::write(&settings, text).unwrap();
    place.lab.agentree(&["adopt", "../mine"]);
}

#[test]
fn nobody_hears_of_a_checkout_of_the_original_after_a_copy_has_taken_it_in() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    place.go_to_backup("deleted");
    let said = place.lab.agentree(&["new", "x"]);
    assert!(said.err.contains("worktree repair"), "{}", said.err);
    place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
    place.lab.agentree(&["adopt", top.to_str().unwrap()]);
    let context = place.lab.hook("SessionStart", Path::new(said.out.trim_end()), &[]);
    let listed = place.lab.agentree(&["ls"]).out;
    assert!(!context.contains("worktree repair") && !listed.contains("worktree repair"), "{context}{listed}");
}

/// We take the branch out of a checkout that is left to the original.
#[test]
fn a_merge_goes_on_on_its_branch_when_a_copy_takes_the_checkout_in() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    for (dir, text) in [(&top, "theirs\n"), (&place.lab.main, "ours\n")] {
        write(dir, &[("a.txt", text)]);
        place.lab.commit_in(dir, "a");
    }
    assert_ne!(say(place.lab.command("git", &top).args(["merge", "main"])).code, 0);
    place.go_to_backup("deleted");
    place.lab.agentree(&["ls"]);
    place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
    place.lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(place.status("code/shop-1"), "## x\nUU a.txt");
}

/// Such as the duplicate that Finder makes, when the original is in the trash.
#[test]
fn checkouts_can_go_on_with_a_copy_that_has_got_the_place_of_the_original() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    write(&top, &[("plan.md", "")]);
    place.go_to_backup("deleted");
    place.lab.agentree(&["ls"]);
    rename(&place.lab.main, &place.top.join("code/shop"));
    place.go_to("code");
    let said = place.lab.agentree_in(&top, &["adopt"]);
    assert_eq!(said.code, 0, "{}", said.err);
    assert_eq!((place.lab.checkout("x"), &*place.status("code/shop-1")), (top, "## x\n?? plan.md"));
}

#[test]
fn a_branch_gets_another_checkout_if_a_copy_goes_on_with_the_first_one() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    place.go_to_backup("elsewhere");
    place.lab.agentree(&["ls"]);
    place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
    place.lab.agentree(&["adopt", top.to_str().unwrap()]);
    place.lab.main = place.top.join("elsewhere");
    let listed = place.lab.agentree(&["ls"]).out;
    assert!(listed.contains("replaced by another checkout"), "{listed}");
    let said = place.lab.agentree(&["new", "x"]);
    assert!(said.err.contains(&format!("{} is another checkout now", top.display())), "{}", said.err);
    let next = Path::new(said.out.trim_end());
    assert_ne!(next, top);
    let said = place.lab.agentree(&["rm", "x"]).err;
    assert!(said.starts_with("x: given back"), "{said}");
    assert_eq!(place.status("code/shop-1"), "## x");
}

#[test]
fn whoever_gives_up_a_checkout_hears_that_something_else_is_in_its_place() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    place.go_to_backup("elsewhere");
    place.lab.agentree(&["ls"]);
    place.lab.git(&["worktree", "repair", top.to_str().unwrap()]);
    place.lab.agentree(&["adopt", top.to_str().unwrap()]);
    place.lab.main = place.top.join("elsewhere");
    let said = place.lab.agentree(&["rm", "x"]).err;
    assert!(said.contains(&format!("there is something else in its place, which stays: {}", top.display())), "{said}");
    assert_eq!(place.status("code/shop-1"), "## x");
}

/// Here, the copy is where Claude Code makes its worktrees.
#[test]
fn a_session_in_a_copy_of_a_checkout_does_not_change_the_original() {
    let place = Place::new();
    let top = place.lab.checkout("x");
    place.lab.settle();
    write(&place.lab.main, &[(".claude/worktrees/notes.txt", "")]);
    let (before, copy) = (place.lab.slots(), place.lab.main.join(".claude/worktrees/copy"));
    copy_dir(&top, &copy);
    assert_eq!(place.lab.hook("SessionStart", &copy, &[]), "");
    assert_eq!(place.lab.slots(), before);
    place.lab.hook("WorktreeCreate", &place.lab.main, &[("name", "copy")]);
    assert_eq!(place.lab.checkout("x"), top);
}

/// Such as that of another user.
#[cfg(unix)]
#[test]
fn an_original_that_cannot_be_read_keeps_its_checkouts_and_databases() {
    for closed in ["code", "code/shop"] {
        let mut place = Place::new();
        let top = place.lab.checkout("x");
        let before = [".git", ".env"].map(|name| read(top.join(name)));
        place.lab.settle();
        write(&place.top, &[("theirs/notes.txt", "")]);
        copy_dir(&place.lab.main, &place.top.join("theirs/shop"));
        let (closed, database) = (place.top.join(closed), value(&top, "DB"));
        set_mode(&closed, 0o000);
        place.go_to("theirs");
        for args in [&["ls"][..], &["rm", "--purge", "x"]] {
            place.lab.agentree_in(&place.lab.main, args);
        }
        place.lab.settle();
        set_mode(&closed, 0o755);
        assert!(place.top.join("server").join(database).exists());
        assert_eq!([".git", ".env"].map(|name| read(top.join(name))), before);
    }
}

// Moves

#[test]
fn a_moved_checkout_is_found_although_another_clone_is_in_the_old_place() {
    let mut place = Place::new();
    let old = place.lab.checkout("x");
    write(&old, &[("plan.md", "")]);
    place.move_dir("code", "work");
    write(&place.top, &[("code/notes.txt", "")]);
    place.lab.git_in(&place.top, &["clone", "-q", "work/shop", "code/shop"]);
    place.go_to("code");
    assert_ne!(place.lab.checkout("y"), old, "it was the path of another branch");
    place.go_to("work");
    assert_eq!(place.lab.checkout("x"), place.top.join("work/shop-1"));
    assert_eq!(place.status("work/shop-1"), "## x\n?? plan.md");
}

/// As soon as another program opens a file for writing, macOS changes the attributes of the file.
#[test]
fn a_moved_repository_is_no_copy_because_other_programs_have_used_it() {
    let mut place = Place::new();
    let settings = read(place.lab.checkout("x").join(".env"));
    place.lab.settle();
    for name in ["home.json", "last-number", "lock"] {
        change_time(&place.lab.main.join(".git/agentree").join(name));
    }
    place.move_dir("code", "work");
    assert_eq!(read(place.lab.checkout("x").join(".env")), settings);
}

/// It leads to the repository by a relative path since everything was moved together.
#[test]
fn whoever_moves_a_checkout_alone_after_a_move_learns_how_to_repair_it() {
    let mut place = Place::new();
    place.lab.checkout("x");
    place.move_dir("code", "work");
    place.lab.agentree(&["ls"]);
    write(&place.top, &[("far/away/notes.txt", "")]);
    let alone = place.top.join("far/away/mine");
    rename(&place.top.join("work/shop-1"), &alone);
    let said = place.lab.agentree_in(&alone, &["adopt"]).err;
    assert!(said.contains("run in the main checkout: git worktree repair "), "{said}");
    place.lab.git(&["worktree", "repair", alone.to_str().unwrap()]);
    assert_eq!(place.lab.agentree_in(&alone, &["adopt"]).code, 0);
}

#[test]
fn variables_lead_to_the_main_checkout_after_every_move() {
    let mut place = Place::new();
    place.lab.checkout("x");
    place.move_dir("code", "work");
    place.lab.agentree(&["ls"]);
    place.move_dir("work", "third");
    let said = place.lab.agentree_in(&place.top.join("third/shop-1"), &["env"]).out;
    assert!(said.contains(place.lab.main.to_str().unwrap()), "{said}");
    assert!(!said.contains(place.top.join("work").to_str().unwrap()), "{said}");
}

#[test]
fn a_path_does_not_come_back_in_another_clone() {
    let mut place = Place::with("dir = \"../../trees\"");
    let old = place.lab.checkout("x");
    place.lab.agentree(&["rm", "x"]);
    place.lab.settle();
    write(&place.top, &[("second/notes.txt", "")]);
    place.lab.git_in(&place.top, &["clone", "-q", "code/shop", "second/shop"]);
    place.go_to("second");
    let new = place.lab.checkout("y");
    assert!(new != old && new.parent() == old.parent(), "{}", new.display());
}

#[test]
fn submodules_of_all_checkouts_work_after_a_move() {
    for has_git_repaired_them in [false, true] {
        let mut place = Place::new();
        place.add_submodule();
        let made = ["x", "y"].map(|branch| place.lab.checkout(branch));
        place.lab.settle();
        let renamed = place.top.join("code/store");
        rename(&place.lab.main, &renamed);
        place.lab.main = renamed;
        if has_git_repaired_them {
            place.lab.git(&["worktree", "repair"]);
        }
        place.lab.agentree(&["ls"]);
        for top in &made {
            let of_library = place.lab.git_in(&top.join("lib"), &["rev-parse", "--show-toplevel"]);
            assert_eq!(common::real(Path::new(&of_library)), top.join("lib"));
        }
        assert_eq!(["code/shop-1", "code/shop-2"].map(|top| place.status(top)), ["## x", "## y"]);
    }
}

#[test]
fn another_spelling_of_its_name_changes_nothing_for_a_checkout() {
    let mut place = Place::new();
    let top = place.lab.checkout("x");
    let settings = read(top.join(".env"));
    place.lab.settle();
    let renamed = place.top.join("code/Shop");
    rename(&place.lab.main, &renamed);
    place.lab.main = renamed;
    assert_eq!((place.lab.checkout("x"), read(top.join(".env"))), (top, settings));
    place.lab.agentree(&["rm", "x"]);
    place.lab.settle();
}

/// macOS shows everything a second time in there. On Linux, somebody can mount a directory twice.
#[cfg(target_os = "macos")]
#[test]
fn whoever_comes_by_a_second_path_changes_nothing_even_where_nobody_can_write() {
    let place = Place::new();
    place.lab.checkout("x");
    place.lab.settle();
    let (before, of_agentree) = (place.lab.slots(), place.lab.main.join(".git/agentree"));
    let second = Path::new("/System/Volumes/Data").join(place.lab.main.strip_prefix("/").unwrap());
    let event = json!({ "hook_event_name": "WorktreeCreate", "session_id": "s", "cwd": second, "name": "y" });
    for (mode, can_write) in [(0o555, false), (0o755, true)] {
        set_mode(&of_agentree, mode);
        let said = place.lab.hook_with(&event, &[]);
        set_mode(&of_agentree, 0o755);
        assert_eq!(said.code == 0, can_write, "{}", said.err);
        place.lab.settle();
        assert_eq!((place.status("code/shop-1"), &place.lab.slots()[0]), ("## x".to_owned(), &before[0]));
    }
}

/// A link stands for a second mount of a network volume, where the directory has another number.
#[cfg(unix)]
#[test]
fn a_repository_is_no_copy_of_itself_because_of_a_second_mount() {
    let place = Place::new();
    let settings = read(place.lab.checkout("x").join(".env"));
    place.lab.settle();
    let (known, second) = (place.top.join("home/repositories"), place.top.join("second"));
    let known = known.join(&names_in(&known)[0]);
    let mut sight: serde_json::Value = serde_json::from_str(&read(&known)).unwrap();
    (sight["path"], sight["number"]) = (json!(second), json!("1"));
    std::fs::write(&known, sight.to_string()).unwrap();
    std::fs::create_dir(&second).unwrap();
    common::link(&place.lab.main.join(".git/agentree"), &second.join("agentree"));
    assert!(!place.lab.agentree(&["ls"]).err.contains("copy"));
    assert_eq!(read(place.lab.checkout("x").join(".env")), settings);
}

// Containers

/// In a container, the whole project is somewhere else.
#[test]
fn git_works_on_both_sides_of_a_container_after_one_command_on_each() {
    let mut place = Place::new();
    place.lab.checkout("x");
    let states = |place: &Place, dir: &str| ["shop-1", "shop-2"].map(|name| place.status(&format!("{dir}/{name}")));
    place.move_dir("code", "workspaces");
    let said = place.agentree_in_container(&["new", "y"]);
    assert_eq!(said.code, 0, "{}", said.err);
    assert_eq!(states(&place, "workspaces"), ["## x", "## y"]);
    place.move_dir("workspaces", "code");
    place.lab.agentree(&["ls"]);
    assert_eq!(states(&place, "code"), ["## x", "## y"]);
    place.move_dir("code", "workspaces");
    assert_eq!(states(&place, "workspaces"), ["## x", "## y"]);
}

/// Here, the checkouts are inside of the project, so a container has them as well.
#[test]
fn whoever_works_outside_does_not_notice_a_look_from_a_container() {
    let mut place = Place::with("dir = \"trees\"\nreuse-paths = true\n");
    let [used, unused] = ["x", "y"].map(|branch| place.lab.checkout(branch));
    place.lab.agentree(&["rm", "y"]);
    write(&used, &[("new.txt", "")]);
    place.lab.git_in(&used, &["add", "."]);
    place.move_dir("code", "workspaces");
    let said = place.agentree_in_container(&["ls"]);
    assert!(said.code == 0 && said.out.contains("1 uncommitted file"), "{} {}", said.out, said.err);
    place.move_dir("workspaces", "code");
    assert_eq!(place.status("code/shop/trees/shop-1"), "## x\nA  new.txt");
    assert_eq!(place.lab.checkout("z"), unused);
}

#[test]
fn a_repository_is_no_copy_because_a_container_has_changed_its_files() {
    let mut place = Place::new();
    let settings = read(place.lab.checkout("x").join(".env"));
    let before = place.lab.list();
    place.move_dir("code", "workspaces");
    // As `chown -R` does it when the container is started.
    change_time(&place.lab.main.join(".git/agentree/identity"));
    let said = place.agentree_in_container(&["new", "x"]);
    assert_eq!(said.code, 0, "{}", said.err);
    place.move_dir("workspaces", "code");
    assert_eq!(place.lab.list(), before);
    assert_eq!(read(place.top.join("code/shop-1/.env")), settings);
}

/// Each system deletes what it has made.
#[test]
fn a_database_can_be_deleted_although_a_container_has_prepared_a_worktree_of_that_name() {
    let place = Place::new();
    let top = place.top.join("code/mine");
    let adopted = |adopt: &dyn Fn(&[&str]) -> Said| {
        place.lab.git(&["worktree", "add", "-q", "--detach", top.to_str().unwrap()]);
        assert_eq!(adopt(&["adopt", top.to_str().unwrap()]).code, 0);
        value(&top, "DB")
    };
    let of_container = adopted(&|args| place.agentree_in_container(args));
    place.lab.git(&["worktree", "remove", "--force", top.to_str().unwrap()]);
    let ours = adopted(&|args| place.lab.agentree(args));
    place.lab.agentree(&["rm", "--purge", "mine"]);
    let databases = || names_in(&place.top.join("server"));
    let start = Instant::now();
    while databases().contains(&ours) {
        assert!(start.elapsed().as_secs() < 20, "{}", place.lab.agentree(&["ls"]).out);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(databases(), ["shop_dev".to_owned(), of_container]);
}

#[cfg(unix)]
#[test]
fn a_container_that_may_not_write_sees_the_checkouts() {
    let place = Place::new();
    place.lab.checkout("x");
    place.lab.settle();
    let of_agentree = place.lab.main.join(".git/agentree");
    set_mode(&of_agentree, 0o555);
    let said = place.agentree_in_container(&["ls"]);
    set_mode(&of_agentree, 0o755);
    assert!(said.out.contains("x "), "{}{}", said.out, said.err);
}

// Ports

#[test]
fn a_checkout_whose_ports_somebody_else_has_gets_others_and_keeps_its_database() {
    let place = Place::new();
    let top = place.lab.checkout("x");
    let [port, database] = ["PORT", "DB"].map(|name| value(&top, name));
    std::fs::write(place.top.join("server").join(&database), "TYPED IN BY HAND").unwrap();
    let entry = place.give_away(&port);
    let owner = read(&entry);
    let listed = place.lab.agentree(&["ls"]).out;
    assert!(listed.contains("another checkout has its ports"), "{listed}");
    assert!(place.lab.list()[0]["ports"].is_null());
    let shell = place.lab.agentree_in(&top, &["env"]);
    assert!(shell.err.contains("agentree new shop-1") && shell.out.contains("AGENTREE_PORT"), "{}", shell.err);
    let said = place.lab.agentree(&["new", "x"]).err;
    assert!(said.contains("another checkout has its ports now"), "{said}");
    assert!(value(&top, "PORT") != port && value(&top, "DB") == database);
    assert_eq!(read(place.top.join("server").join(database)), "TYPED IN BY HAND");
    place.lab.agentree(&["rm", "x"]);
    place.lab.settle();
    assert_eq!((names_in(&place.top.join("server")), read(entry)), (vec!["shop_dev".to_owned()], owner));
}

#[test]
fn a_session_learns_that_its_checkout_has_other_ports() {
    let place = Place::new();
    let top = place.lab.checkout("x");
    let port = value(&top, "PORT");
    place.give_away(&port);
    let context = place.lab.hook("SessionStart", &top, &[]);
    let new = value(&top, "PORT");
    assert!(new != port && context.contains(&format!("{new} to ")), "{context}");
    assert!(context.contains("another checkout has its ports now"), "{context}");
    let later = place.lab.hook("SessionStart", &top, &[]);
    assert!(!later.contains("another checkout"), "{later}");
}

#[test]
fn a_checkout_can_be_given_back_although_somebody_else_has_its_ports() {
    for args in [&["rm", "x"][..], &["rm", "--purge", "x"]] {
        let place = Place::new();
        let port = value(&place.lab.checkout("x"), "PORT");
        place.lab.settle();
        let entry = place.give_away(&port);
        let owner = read(&entry);
        place.lab.agentree(args);
        place.lab.settle();
        assert_ne!(value(&place.lab.checkout("y"), "PORT"), port);
        assert_eq!((names_in(&place.top.join("server")).len(), read(entry)), (2, owner));
    }
}
