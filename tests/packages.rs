//! Installed packages: when they are copied, and when a package manager has to run.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, link, names_in, path_with, read, real, say, write, write_program};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A project whose packages were installed by pnpm.
fn project() -> Lab {
    let lab = Lab::new(&[(".gitignore", "node_modules\n"), ("package.json", "{}"), ("pnpm-lock.yaml", "one\n")]);
    install(&lab.main, "one\n");
    lab
}

/// Leaves what pnpm leaves.
fn install(top: &Path, lockfile: &str) {
    write(
        top,
        &[
            ("node_modules/.pnpm/lock.yaml", lockfile),
            ("node_modules/.modules.yaml", "{}"),
            ("node_modules/a/index.js", lockfile),
        ],
    );
}

/// Runs agentree with package managers that only write down that they were called, and Yarn also where.
fn agentree(lab: &Lab, args: &[&str]) -> Said {
    let programs = lab.root().join("bin");
    // Like the real one, it writes its record every time.
    let pnpm = [
        "echo installed > node_modules/by-pnpm && cp node_modules/by-pnpm node_modules/.modules.yaml",
        r"echo installed>node_modules\by-pnpm& copy /y node_modules\by-pnpm node_modules\.modules.yaml",
    ];
    write_program(&programs, "pnpm", pnpm[0], pnpm[1]);
    let yarn = ["mkdir -p .yarn && pwd >> .yarn/install-state.gz", r"mkdir .yarn & cd>>.yarn\install-state.gz"];
    write_program(&programs, "yarn", yarn[0], yarn[1]);
    write_program(&programs, "bun", "echo bun > by-bun", "echo bun>by-bun");
    let path = path_with(&programs);
    let said = say(lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main).args(args).env("PATH", path));
    assert_eq!(said.code, 0, "{}", said.err);
    said
}

/// Whether pnpm had to run for the checkout of a new branch, and what agentree has said.
fn runs_pnpm(lab: &Lab) -> (bool, String) {
    let said = agentree(lab, &["new", "x"]);
    (Path::new(said.out.trim_end()).join("node_modules/by-pnpm").exists(), said.err)
}

#[test]
fn packages_of_the_same_lockfile_are_copied() {
    let lab = project();
    assert!(!runs_pnpm(&lab).0);
    assert_eq!(read(lab.root().join("shop-1/node_modules/a/index.js")), "one\n");
}

#[cfg(unix)]
#[test]
fn packages_that_were_copied_only_in_part_are_copied_again() {
    let lab = project();
    for mode in [0o000, 0o000, 0o644] {
        let file = lab.main.join("node_modules/a/index.js");
        std::fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let said = agentree(&lab, &["new", "x"]);
        let is_there = Path::new(said.out.trim_end()).join("node_modules/a/index.js").exists();
        assert_eq!((is_there, said.err.contains("cannot copy node_modules/a/index.js")), (mode != 0, mode == 0));
        agentree(&lab, &["rm", "x"]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1, "it is always the same checkout");
}

/// A project with a branch `x` that has another lockfile.
fn with_another_lockfile() -> Lab {
    let lab = project();
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[("pnpm-lock.yaml", "two\n")]);
    lab.commit("another package");
    lab.git(&["switch", "-q", "main"]);
    install(&lab.main, "one\n");
    lab
}

#[test]
fn packages_of_another_lockfile_are_installed() {
    let (has_run, said) = runs_pnpm(&with_another_lockfile());
    assert!(has_run && !said.contains("instead of copied"), "{said}");
}

/// A project with a branch `x` that has a package itself, and this lockfile.
fn with_tracked_package(lockfile: &str) -> Lab {
    let lab = Lab::new(&[(".gitignore", "node_modules\n"), ("bun.lock", "one")]);
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[("bun.lock", lockfile), ("node_modules/a/index.js", "patched")]);
    lab.git(&["add", "-f", "node_modules/a/index.js"]);
    lab.commit("a patch");
    lab.git(&["switch", "-q", "main"]);
    wait();
    write(&lab.main, &[("node_modules/a/index.js", "one"), ("node_modules/b/index.js", "one")]);
    lab
}

/// To install the others would change files of the branch. Those that git writes look as if they had just been installed.
#[test]
fn packages_that_may_be_missing_next_to_those_that_git_tracks_are_mentioned() {
    for (lockfile, is_mentioned) in [("one", false), ("two", true)] {
        let said = agentree(&with_tracked_package(lockfile), &["new", "x"]);
        assert_eq!(said.err.contains("to install them: bun install"), is_mentioned, "{lockfile}: {}", said.err);
        assert!(!Path::new(said.out.trim_end()).join("by-bun").exists(), "{lockfile}");
    }
}

/// Git names the packages one by one because of them.
#[test]
fn packages_next_to_hidden_files_that_git_tracks_are_installed() {
    let hidden = [".gitkeep", ".htaccess"];
    let rules = (".gitignore", "/node_modules/*\n!/node_modules/.*\n");
    let tracked = [rules, ("node_modules/.gitkeep", ""), ("node_modules/.htaccess", ""), ("bun.lock", "one")];
    for is_used in [false, true] {
        let lab = with_branch(&tracked, &[("bun.lock", "two")], &[("node_modules/a/index.js", "one")]);
        if is_used {
            assert_eq!(orders(&lab, "bun", "w").1, [""; 0]);
            lab.agentree(&["rm", "w"]);
            lab.settle();
        }
        let (top, orders) = orders(&lab, "bun", "x");
        assert_eq!((orders.len(), names_in(&top.join("node_modules"))), (1, hidden.map(str::to_owned).to_vec()));
        assert_eq!(lab.slots().len(), 1);
    }
}

/// They are installed as the note says. But what is new in a package that git has may be somebody's work.
#[test]
fn packages_next_to_those_that_git_tracks_are_nobodys_work() {
    let lab = with_tracked_package("two");
    let is_mentioned = |said: &Said| said.err.contains("to install them: bun install");
    let said = agentree(&lab, &["new", "x"]);
    let top = PathBuf::from(said.out.trim_end());
    wait();
    write(
        &top,
        &[("node_modules/c/index.js", "two"), ("node_modules/@d/e/index.js", ""), ("node_modules/a/new.js", "")],
    );
    let released = agentree(&lab, &["rm", "x"]).err.replace('\\', "/");
    assert!(is_mentioned(&said) && released.contains("kept   node_modules/a/new.js for"), "{}{released}", said.err);
    lab.settle();
    assert!(is_mentioned(&agentree(&lab, &["new", "x"])));
}

/// Whoever looks at the directory with the Finder leaves a file there, and tools have their caches in it.
#[test]
fn packages_that_git_tracks_are_not_missing_because_of_a_hidden_file_next_to_them() {
    let tracked = [(".gitignore", ".DS_Store\n"), ("node_modules/a/index.js", ""), ("bun.lock", "one")];
    let lab = with_branch(&tracked, &[("bun.lock", "two")], &[("node_modules/.DS_Store", "")]);
    let said = agentree(&lab, &["new", "x"]);
    assert!(said.code == 0 && !said.err.contains("may be missing"), "{}", said.err);
}

/// Git names the others one by one if it tracks one of them in the main checkout as well.
#[test]
fn packages_may_also_be_missing_if_git_tracks_one_of_them_for_all_branches() {
    let rules = (".gitignore", "node_modules/*\n!node_modules/a\n");
    let tracked = [rules, ("bun.lock", "one"), ("node_modules/a/index.js", "patched")];
    let lab = with_branch(&tracked, &[("bun.lock", "two")], &[("node_modules/b/index.js", "one")]);
    let is_mentioned = |branch: &str| agentree(&lab, &["new", branch]).err.contains("to install them: bun install");
    assert_eq!(["x", "y"].map(is_mentioned), [true, false]);
}

#[test]
fn packages_that_a_branch_has_committed_are_not_missing_whatever_git_ignores_among_them() {
    let record = "vendor/composer/installed.json";
    let tracked = [(".gitignore", "*.log\n"), ("composer.json", "{}"), ("composer.lock", "one"), (record, "one")];
    let lab = with_branch(&tracked, &[("composer.lock", "two"), (record, "two")], &[("vendor/a/a.log", "")]);
    let said = agentree(&lab, &["new", "x"]);
    assert!(!said.err.contains("missing"), "{}", said.err);
}

/// Two package managers can use the same directory.
#[test]
fn gems_are_installed_beside_packages_for_php() {
    let tracked = [(".gitignore", "vendor/bundle\nvendor/a\n"), ("composer.json", "{}"), ("Gemfile.lock", "one")];
    let lab = with_branch(&tracked, &[("Gemfile.lock", "two")], &[("vendor/bundle/a.rb", ""), ("vendor/a/a.php", "")]);
    assert_eq!(orders(&lab, "bundle", "x").1, ["install"]);
}

/// Nobody can tell which packages belong to the branch, but only where it asks for others. On Windows, a Python environment is
/// not copied anyway.
#[test]
fn packages_may_be_missing_if_git_tracks_no_lockfile_and_the_branch_asks_for_others() {
    let rules = (".gitignore", "node_modules\n.venv\nvendor/bundle\nvendor/composer\n*lock*\n");
    let own = r#"{"version": "2", "dependencies": {"a": "1"}}"#;
    for (file, [main, branch], installed, command) in [
        ("package.json", [own, r#"{"dependencies": {"a": "2"}}"#], "node_modules/.modules.yaml", Some("pnpm install")),
        ("package.json", [own, r#"{"dependencies": {"a": "1"}}"#], "node_modules/.package-lock.json", None),
        (
            "api/pyproject.toml",
            ["[project]", "[tool.uv]"],
            "api/.venv/pyvenv.cfg",
            cfg!(unix).then_some("pip install -e ."),
        ),
        (
            "composer.json",
            ["{}", r#"{"require": {"a": "1"}}"#],
            "vendor/composer/installed.json",
            Some("composer install"),
        ),
        ("Gemfile", ["gem 'a'", "gem 'b'"], "vendor/bundle/a.rb", Some("bundle install")),
    ] {
        let lab = with_branch(&[rules, (file, main)], &[(file, branch)], &[(installed, ""), ("Gemfile.lock", "")]);
        let said = lab.agentree(&["new", "x"]).err;
        let shown = file.replace('/', std::path::MAIN_SEPARATOR_STR);
        let note = |command| said.contains(&format!("because {shown}")) && said.contains(command);
        assert_eq!(said.contains("packages may be missing"), command.is_some(), "{file}: {said}");
        assert!(command.is_none_or(note), "{file}: {said}");
        assert!(!lab.agentree(&["new", "y"]).err.contains("missing"), "{file}");
    }
}

/// Git writes them before the others come, and takes them away for the next branch.
#[test]
fn packages_that_git_tracks_come_and_go_with_their_branch() {
    for lockfile in ["one", "two"] {
        let lab = with_tracked_package(lockfile);
        for (branch, text) in [("y", "one"), ("x", "patched"), ("z", "one")] {
            let modules = Path::new(agentree(&lab, &["new", branch]).out.trim_end()).join("node_modules");
            let found = ["a/index.js", "b/index.js"].map(|path| read(modules.join(path)));
            assert_eq!(found, [text, "one"], "{lockfile}: {branch}");
            agentree(&lab, &["rm", branch]);
            lab.settle();
        }
        assert_eq!(lab.slots().len(), 1);
    }
}

/// To install others for one branch would change them for all.
#[test]
fn packages_are_not_shared_even_if_the_settings_say_so() {
    let lab = project();
    write(&lab.main, &[("agentree.toml", "[files]\nshare = [\"node_modules\"]\n")]);
    let said = agentree(&lab, &["new", "x"]);
    assert!(said.err.contains("node_modules is not shared"), "{}", said.err);
    let modules = Path::new(said.out.trim_end()).join("node_modules");
    assert!(modules.join("a/index.js").exists() && !modules.is_symlink());
}

/// Package managers use the same directory, and each has a lockfile of its own.
#[test]
fn packages_of_another_package_manager_do_not_stay_for_the_next_branch() {
    let lab = project();
    lab.git(&["switch", "-q", "-c", "x"]);
    lab.git(&["mv", "pnpm-lock.yaml", "yarn.lock"]);
    write(&lab.main, &[(".gitignore", "node_modules\n.yarn\n")]);
    lab.commit("another package manager");
    lab.git(&["switch", "-q", "main"]);
    let checkout = |branch| PathBuf::from(agentree(&lab, &["new", branch]).out.trim_end());
    let release = |branch| {
        agentree(&lab, &["rm", branch]);
        lab.settle();
    };
    checkout("w");
    release("w");
    write(&checkout("x"), &[("node_modules/a/index.js", "installed by Yarn")]);
    release("x");
    assert_eq!(read(checkout("y").join("node_modules/a/index.js")), "one\n");
    assert_eq!(lab.slots().len(), 1);
}

/// Its lockfile is gone when the checkout is given back, but the next branch has it again.
#[test]
fn packages_do_not_stay_if_a_branch_has_changed_to_another_package_manager() {
    let lab = project();
    let top = PathBuf::from(agentree(&lab, &["new", "x"]).out.trim_end());
    lab.git_in(&top, &["mv", "pnpm-lock.yaml", "yarn.lock"]);
    write(&top, &[("node_modules/a/index.js", "installed by Yarn")]);
    lab.git_in(&top, &["commit", "-q", "-m", "another package manager"]);
    agentree(&lab, &["rm", "x"]);
    lab.settle();
    let next = PathBuf::from(agentree(&lab, &["new", "y"]).out.trim_end());
    assert_eq!(read(next.join("node_modules/a/index.js")), "one\n");
    assert_eq!(lab.slots().len(), 1, "it is the same checkout");
}

/// Such as a large program that tests have downloaded. The cache around it is not copied. For another lockfile, Bun
/// installs from nothing, and in a used checkout, the packages are replaced.
#[test]
fn what_is_shared_inside_of_packages_is_linked_in_every_checkout() {
    let shared = "node_modules/.cache/store";
    let (config, program) = (format!("[files]\nshare = [\"{shared}\"]\n"), format!("{shared}/program"));
    let untracked = [("agentree.toml", &*config), (&*program, ""), ("node_modules/a/index.js", "")];
    let lab = with_branch(&[("bun.lock", "one")], &[("bun.lock", "two")], &untracked);
    for branch in ["y", "x", "z"] {
        let link = orders(&lab, "bun", branch).0.join(shared);
        assert!(link.exists() && real(&link) == lab.main.join(shared), "{branch}");
        lab.agentree(&["rm", branch]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1, "it is the same checkout");
}

/// Package managers do not look at the files, so nobody else would notice.
#[test]
fn installed_packages_get_to_the_next_branch_unless_somebody_has_edited_them() {
    for is_edited in [false, true] {
        let lab = with_another_lockfile();
        lab.git(&["branch", "y", "x"]);
        let (top, _) = orders(&lab, "pnpm", "x");
        if is_edited {
            write(&top, &[("node_modules/a/index.js", "debugger")]);
        }
        lab.agentree(&["rm", "x"]);
        lab.settle();
        let (_, given) = orders(&lab, "pnpm", "y");
        assert_eq!((lab.slots().len(), !given.is_empty()), (1, is_edited), "{given:?}");
    }
}

/// npm and Bun change nothing but the directory around a package when they remove it.
#[test]
fn packages_that_a_branch_has_removed_are_there_again_for_the_next_one() {
    let lab = Lab::new(&[
        (".gitignore", "node_modules\nvendor\n"),
        ("package.json", "{}"),
        ("package-lock.json", "{}"),
        ("web/package.json", "{}"),
        ("composer.json", "{}"),
        ("composer.lock", "{}"),
        ("app/Gemfile.lock", ""),
    ]);
    let removed = [
        "node_modules/foo",
        "node_modules/@scope/foo",
        "node_modules/foo/lib",
        "web/node_modules/foo",
        "vendor/author",
        "vendor/other/foo",
        "app/vendor/bundle/ruby/3.4.0/gems/foo-1.0",
    ];
    let files = removed.map(|dir| format!("{dir}/file"));
    write(&lab.main, &files.each_ref().map(|file| (&**file, "")));
    let others = ["node_modules/@scope/bar/file", "web/node_modules/bar/file", "vendor/other/bar/file"];
    write(&lab.main, &others.map(|file| (file, "")));
    for (dir, file) in removed.iter().zip(&files) {
        let top = lab.checkout("x");
        wait();
        std::fs::remove_dir_all(top.join(dir)).unwrap();
        lab.agentree(&["rm", "x"]);
        lab.settle();
        assert!(lab.checkout("y").join(file).exists(), "{dir}");
        lab.agentree(&["rm", "y"]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1, "it is the same checkout");
}

/// The development server of Vite makes one in nearly every checkout.
#[test]
fn a_cache_among_packages_is_no_reason_to_replace_them() {
    let lab = with_branch(&[("package-lock.json", "{}")], &[], &[("node_modules/a/index.js", "one")]);
    let caches = ["node_modules/.vite/deps/a.js", "node_modules/.cache/a", "node_modules/.tmp/app.tsbuildinfo"];
    write(&lab.checkout("x"), &caches.map(|cache| (cache, "")));
    lab.agentree(&["rm", "x"]);
    lab.settle();
    // Only shows where the packages of the next branch come from.
    write(&lab.main, &[("node_modules/a/index.js", "two")]);
    assert_eq!(read(lab.checkout("y").join("node_modules/a/index.js")), "one");
}

/// What is missing in both was in the lockfile when the checkout was made.
#[test]
fn packages_are_not_complete_because_the_main_checkout_lacks_the_same_ones() {
    let installed = [("node_modules/foo/index.js", ""), ("node_modules/bar/index.js", "")];
    let lab = with_branch(&[("bun.lock", "one")], &[], &installed);
    let (top, _) = orders(&lab, "bun", "x");
    write(&lab.main, &[("bun.lock", "two")]);
    lab.commit("without a package");
    lab.git_in(&top, &["merge", "-q", "main"]);
    wait();
    for top in [&lab.main, &top] {
        std::fs::remove_dir_all(top.join("node_modules/foo")).unwrap();
    }
    lab.git(&["branch", "old", "main~1"]);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    assert_eq!(orders(&lab, "bun", "old").1, ["install --frozen-lockfile"]);
}

#[test]
fn a_package_that_the_main_checkout_does_not_have_yet_is_installed_again_for_the_next_branch() {
    let lab = project();
    wait();
    write(&lab.main, &[("pnpm-lock.yaml", "two\n")]);
    lab.commit("another package");
    let package = |branch| Path::new(agentree(&lab, &["new", branch]).out.trim_end()).join("node_modules/by-pnpm");
    let of_x = package("x");
    wait();
    std::fs::remove_file(of_x).unwrap();
    agentree(&lab, &["rm", "x"]);
    lab.settle();
    assert!(package("y").exists());
}

/// The compiler would believe that the results are there.
#[test]
fn packages_that_replace_those_of_another_branch_come_without_records_of_a_compiler() {
    let lab = with_another_lockfile();
    let record = "node_modules/.tmp/app.tsbuildinfo";
    write(&lab.main, &[(record, "{}")]);
    assert!(runs_pnpm(&lab).0);
    agentree(&lab, &["rm", "x"]);
    lab.settle();
    let said = agentree(&lab, &["new", "y"]);
    let top = Path::new(said.out.trim_end());
    assert_eq!((read(top.join("node_modules/a/index.js")).as_str(), top.join(record).exists()), ("one\n", false));
}

/// Nobody knows which command has filled the environment.
#[test]
fn another_list_of_packages_for_pip_is_mentioned() {
    let lab = Lab::new(&[(".gitignore", ".venv\n"), ("requirements.txt", "one\n")]);
    write(&lab.main, &[(".venv/pyvenv.cfg", "")]);
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[("requirements.txt", "two\n")]);
    lab.commit("another package");
    lab.git(&["switch", "-q", "main"]);
    let is_mentioned = |branch: &str| lab.agentree(&["new", branch]).err.contains("this branch has other requirements");
    assert_eq!(["x", "y"].map(is_mentioned), [true, false]);
    // Another branch gets the checkout, and nobody knows whether they are there.
    lab.git(&["branch", "z", "x"]);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    assert!(is_mentioned("z") && lab.slots().len() == 2);
}

/// Otherwise the scripts of packages would change the environment that is active in the main checkout.
#[test]
fn a_package_manager_finds_the_tools_of_the_checkout() {
    let lab = with_another_lockfile();
    let programs = Path::new("node_modules").join(".bin");
    let (unix, windows) = ("echo $PATH > node_modules/seen", r"echo %PATH%> node_modules\seen");
    write_program(&lab.main.join(&programs), "pnpm", unix, windows);
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "x"]).env("PATH", path_with(&lab.main.join(&programs))));
    let top = Path::new(said.out.trim_end());
    let seen = read(top.join("node_modules/seen"));
    assert!(seen.starts_with(top.join(programs).to_str().unwrap()), "{seen}");
}

#[test]
fn a_script_of_a_package_finds_the_database_of_the_checkout() {
    let lab = with_another_lockfile();
    let settings = "[[database]]\nname = 'shop'\ncreate = 'echo made> ../database'\ndrop = 'exit 0'\n";
    write(&lab.main, &[("agentree.toml", settings)]);
    let programs = lab.root().join("bin");
    write_program(&programs, "pnpm", "cp ../database node_modules/seen", r"copy ..\database node_modules\seen");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "x"]).env("PATH", path_with(&programs)));
    assert_eq!(said.code, 0, "{}", said.err);
    assert_eq!(read(Path::new(said.out.trim_end()).join("node_modules/seen")).trim_end(), "made");
}

/// Gives the lockfile a later time than the packages have, as switching to another branch and back does.
fn renew_lockfile(lab: &Lab, text: &str) {
    wait();
    write(&lab.main, &[("pnpm-lock.yaml", text)]);
    lab.git(&["status"]);
}

#[test]
fn a_new_time_of_the_lockfile_is_no_reason_to_install() {
    let lab = project();
    renew_lockfile(&lab, "one\n");
    assert!(!runs_pnpm(&lab).0);
}

#[test]
fn outdated_packages_of_the_main_checkout_are_named_as_the_reason() {
    let lab = project();
    renew_lockfile(&lab, "two\n");
    lab.commit("another package");
    let (has_run, said) = runs_pnpm(&lab);
    assert!(has_run && said.contains("instead of copied"), "{said}");
}

#[test]
fn the_top_of_a_checkout_is_named_without_a_slash_at_its_end() {
    let lab = project();
    renew_lockfile(&lab, "two\n");
    lab.commit("another package");
    let (advice, said) = (if cfg!(windows) { "shop; pnpm" } else { "shop && pnpm" }, runs_pnpm(&lab).1);
    assert!(said.contains(advice), "{said}");
    let programs = lab.root().join("bin");
    write_program(&programs, "pnpm", "exit 1", "exit 1");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", "y"]).env("PATH", path_with(&programs))).err;
    assert!(said.contains(&format!("failed in {}\n", real(lab.root()).join("shop-2").display())), "{said}");
}

/// The advice to install them in the main checkout would change nothing.
#[test]
fn packages_that_are_only_new_in_the_main_checkout_are_not_mentioned() {
    let lab = project();
    renew_lockfile(&lab, "two\n");
    let (has_run, said) = runs_pnpm(&lab);
    assert!(has_run && !said.contains("instead of copied"), "{said}");
}

/// Otherwise `pnpm store prune` would delete packages that the checkout uses.
#[test]
fn a_copy_of_links_into_the_store_of_pnpm_is_registered() {
    let lab = project();
    let store = lab.root().join("store");
    let state = serde_json::json!({ "storeDir": store, "virtualStoreDir": store.join("links") });
    write(&lab.main, &[("node_modules/.modules.yaml", &state.to_string())]);
    if cfg!(windows) && names_in(&store.join("projects")).is_empty() && runs_pnpm(&lab).0 {
        return;
    }
    let top = lab.checkout("x");
    let known = names_in(&store.join("projects"));
    assert!(known.len() == 1 && known[0].len() == 32, "{known:?}");
    assert_eq!(std::fs::canonicalize(store.join("projects").join(&known[0])).unwrap(), top.canonicalize().unwrap());
}

/// Without block sharing, a package manager may give one file several names. pnpm and Bun do that with the files of a
/// package that is a directory of the project, and Yarn with packages that a project has twice.
#[test]
fn files_that_only_this_project_has_stay_apart() {
    let (pnpm, bun) = ("resolution: {directory: ui, type: directory}", r#""ui": ["ui@file:ui", {}]"#);
    for (file, package, record, text) in [
        ("ui/index.js", "node_modules/ui", "node_modules/.pnpm/lock.yaml", pnpm),
        ("ui/index.js", "node_modules/ui", "bun.lock", bun),
        ("web/node_modules/a/ui/index.js", "web/node_modules/b/ui", "web/node_modules/.yarn-state.yml", ""),
    ] {
        let lab = Lab::new(&[(".gitignore", "node_modules\n"), (record, text), ("package.json", "{}")]);
        write(&lab.main, &[(file, "main\n"), (&format!("{package}/new"), "")]);
        let installed = Path::new(package).join("index.js");
        std::fs::hard_link(lab.main.join(file), lab.main.join(&installed)).unwrap();
        std::fs::write(lab.checkout("x").join(installed), "changed\n").unwrap();
        assert_eq!(read(lab.main.join(file)), "main\n", "{record}");
    }
}

#[test]
fn links_between_packages_stay_inside_of_each_checkout() {
    let lab = Lab::new(&[(".gitignore", "node_modules\n"), ("packages/a/name", "a"), ("packages/b/name", "b")]);
    // As package managers make them on Windows.
    let links = [("node_modules/a", "packages/a"), ("node_modules/@shop/b", "packages/b")];
    std::fs::create_dir_all(lab.main.join("node_modules/@shop")).unwrap();
    links.iter().for_each(|(place, target)| link(&lab.main.join(target), &lab.main.join(place)));
    let is_right = |top: &Path| links.iter().all(|(place, target)| real(&top.join(place)) == top.join(target));
    let first = lab.checkout("x");
    assert!(is_right(&first), "in a new checkout");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let second = lab.checkout("y");
    assert!(second != first && lab.slots().len() == 1 && is_right(&second), "in a used checkout");
}

/// If Yarn installs like pnpm, it starts programs by the absolute paths in a file that only it can write.
#[test]
fn packages_that_only_work_in_their_place_are_installed_there() {
    let lab = Lab::new(&[(".gitignore", "node_modules\n.yarn/*\n"), ("package.json", "{}"), ("yarn.lock", "")]);
    write(&lab.main, &[("node_modules/.store/a/index.js", ""), (".yarn/install-state.gz", "main")]);
    let mut places = Vec::new();
    for branch in ["x", "y"] {
        let top = real(Path::new(agentree(&lab, &["new", branch]).out.trim_end()));
        assert!(top.join("node_modules/.store/a/index.js").exists(), "copied");
        assert_eq!(real(Path::new(read(top.join(".yarn/install-state.gz")).trim_end())), top);
        agentree(&lab, &["rm", branch]);
        lab.settle();
        places.push(top);
    }
    assert!(places[0] != places[1] && lab.slots().len() == 1, "the second one was a used checkout");
}

/// Nothing may be left of the installation that somebody has changed, not even if it has to work in the same place again.
#[test]
fn packages_that_were_changed_by_hand_are_installed_from_the_beginning() {
    let settings = [("agentree.toml", "reuse-paths = true\n"), ("package.json", "{}"), ("yarn.lock", "")];
    let lab = Lab::new(&[&[(".gitignore", "node_modules\n.yarn/*\n")], &settings[..]].concat());
    let (package, state) = ("node_modules/.store/a/index.js", ".yarn/install-state.gz");
    write(&lab.main, &[(package, "original"), (state, "main")]);
    for branch in ["x", "y"] {
        let said = agentree(&lab, &["new", branch]);
        let top = Path::new(said.out.trim_end());
        assert_eq!(
            (read(top.join(package)).as_str(), read(top.join(state)).lines().count()),
            ("original", 1),
            "{branch}"
        );
        write(top, &[(package, "changed")]);
        agentree(&lab, &["rm", branch]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1);
}

/// Pixi makes it again when it is used.
#[test]
fn an_environment_that_only_works_in_its_place_is_named() {
    for rules in [".pixi/*\n!.pixi/config.toml\n", ".pixi\n"] {
        let lab = Lab::new(&[(".gitignore", rules)]);
        write(&lab.main, &[(".pixi/envs/default/conda-meta/history", ""), (".pixi/config.toml", "")]);
        lab.git(&["add", "-A"]);
        lab.git(&["commit", "-q", "--allow-empty", "-m", "settings"]);
        let said = agentree(&lab, &["new", "x"]);
        assert_eq!(names_in(&Path::new(said.out.trim_end()).join(".pixi")), ["config.toml"], "{rules}");
        let is_named = said.err.replace('\\', "/").contains("install it here: .pixi/envs");
        assert!(is_named, "{rules}: {}", said.err);
    }
}

const GENERATOR: &str = "generator client {\n  provider = \"prisma-client-js\"\n}\n";

/// A project with a Prisma that only writes down that it was called, and a branch `x` with another schema.
fn with_prisma(version: &str) -> Lab {
    let lab = project();
    write(&lab.main, &[("prisma/schema.prisma", GENERATOR)]);
    lab.commit("schema");
    let programs = lab.main.join("node_modules/.bin");
    write_program(&programs, "prisma", "echo $1 > node_modules/by-prisma", r"echo %1>node_modules\by-prisma");
    write(&lab.main, &[("node_modules/prisma/package.json", &format!(r#"{{"version": "{version}"}}"#))]);
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[("prisma/schema.prisma", &format!("{GENERATOR}model B {{ id Int @id }}\n"))]);
    lab.commit("another schema");
    lab.git(&["switch", "-q", "main"]);
    // Prisma aligns what it writes into the client.
    let schema = GENERATOR.replace("provider =", "provider   =");
    let client =
        [("node_modules/@prisma/client/index.js", ""), ("node_modules/.prisma/client/schema.prisma", &*schema)];
    write(&lab.main, &client);
    lab
}

/// Whether Prisma has to run for the checkout of a new branch.
fn runs_prisma(lab: &Lab, branch: &str) -> bool {
    let program_has_run = lab.checkout(branch).join("node_modules/by-prisma");
    program_has_run.exists() && read(program_has_run).trim() == "generate"
}

#[test]
fn a_prisma_client_is_generated_for_another_schema() {
    let lab = with_prisma("7.8.0");
    assert!(runs_prisma(&lab, "x"));
    write(&lab.main, &[("prisma/schema.prisma", &format!("{GENERATOR}model C {{ id Int @id }}\n"))]);
    lab.commit("a schema from somebody else, for which the main checkout has no client yet");
    assert!(runs_prisma(&lab, "y"));
}

#[test]
fn a_missing_prisma_client_is_generated() {
    let lab = with_prisma("7.8.0");
    std::fs::remove_file(lab.main.join("node_modules/.prisma/client/schema.prisma")).unwrap();
    assert!(runs_prisma(&lab, "y"));
}

#[test]
fn a_failure_of_prisma_is_reported_with_the_directory() {
    let lab = with_prisma("7.8.0");
    write_program(&lab.main.join("node_modules/.bin"), "prisma", "exit 1", "exit 1");
    let said = lab.agentree_in(&lab.main, &["new", "x"]).err;
    let top = real(lab.root()).join("shop-1");
    assert!(said.contains(&format!("prisma generate failed in {}\n", top.display())), "{said}");
}

/// Both can take long, and Prisma only reads the schema. Here, each waits until the other one has begun.
#[cfg(unix)]
#[test]
fn a_prisma_client_is_generated_while_databases_are_made() {
    let lab = with_prisma("7.8.0");
    let meet = |own: &str, other: &str| {
        let [own, other] = [own, other].map(|name| lab.root().join(name).display().to_string());
        format!("touch {own}; for i in $(seq 200); do [ ! -e {other} ] || exit 0; sleep 0.05; done; exit 1")
    };
    write_program(&lab.main.join("node_modules/.bin"), "prisma", &meet("one", "two"), "");
    let database = format!("[[database]]\nname = 'shop'\ncreate = '{}'\ndrop = 'exit 0'\n", meet("two", "one"));
    write(&lab.main, &[("agentree.toml", &database)]);
    let said = lab.agentree(&["new", "x"]);
    assert_eq!(said.code, 0, "{}", said.err);
}

/// Switching to another branch and back gives the schema a new time.
#[test]
fn a_prisma_client_is_copied_for_the_same_schema() {
    let lab = with_prisma("7.8.0");
    wait();
    write(&lab.main, &[("prisma/schema.prisma", GENERATOR)]);
    assert!(!runs_prisma(&lab, "y"));
}

/// The newer generator writes the schema into its code, with all files in one text.
#[test]
fn a_prisma_client_knows_all_files_of_its_schema() {
    let lab = with_prisma("7.8.0");
    let schema = "generator client {\n  provider = \"prisma-client\"\n  output = \"../client\"\n}\n";
    let model = "model A {\n  id Int @id\n}\n";
    let code =
        format!("const config = {{\n  \"inlineSchema\": {},\n}}\n", serde_json::json!(format!("{model}\n{schema}")));
    write(&lab.main, &[(".gitignore", "node_modules\nclient\n"), ("client/internal/class.ts", &code)]);
    write(&lab.main, &[("prisma/schema.prisma", schema), ("prisma/a.prisma", model)]);
    lab.commit("a schema in two files");
    assert!(!runs_prisma(&lab, "y"));
    write(&lab.main, &[("prisma/b.prisma", "model B {\n  id Int @id\n}\n")]);
    lab.commit("a third one");
    assert!(runs_prisma(&lab, "z"));
    for name in ["a", "b"] {
        std::fs::remove_file(lab.main.join(format!("prisma/{name}.prisma"))).unwrap();
    }
    lab.commit("only the first one");
    assert!(runs_prisma(&lab, "w"));
}

/// Whoever writes a schema knows when it is finished.
#[test]
fn a_prisma_client_is_not_generated_for_a_modified_schema() {
    let lab = with_prisma("7.8.0");
    let own = own_worktree(&lab);
    write(&own, &[("prisma/schema.prisma", &format!("{GENERATOR}model B {{"))]);
    assert_eq!(lab.agentree_in(&own, &["adopt"]).code, 0);
    assert!(own.join("node_modules/.prisma").exists() && !own.join("node_modules/by-prisma").exists());
}

/// Whoever has committed it decides when it is generated.
#[test]
fn a_prisma_client_that_git_tracks_stays() {
    let lab = with_prisma("7.8.0");
    let schema = GENERATOR.replace('}', "  output = \"../generated/client\"\n}");
    // The client has a manifest and a copy of the schema that it was made from.
    write(&lab.main, &[("generated/client/package.json", "{}"), ("generated/client/schema.prisma", &schema)]);
    write(&lab.main, &[("prisma/schema.prisma", &format!("{schema}model B {{ id Int @id }}\n"))]);
    lab.commit("a client for everybody");
    assert!(!runs_prisma(&lab, "y"));
}

/// With the global virtual store of pnpm, the package is a link to a place that all projects use.
#[test]
fn a_prisma_client_that_other_checkouts_use_is_left_alone() {
    let lab = with_prisma("7.8.0");
    std::fs::remove_dir_all(lab.main.join("node_modules/@prisma/client")).unwrap();
    let store = lab.root().join("store/node_modules");
    write(&store, &[("@prisma/client/index.js", ""), (".prisma/client/schema.prisma", "")]);
    link(&store.join("@prisma/client"), &lab.main.join("node_modules/@prisma/client"));
    let said = lab.agentree(&["new", "x"]);
    assert!(said.err.contains("the Prisma client may not fit this branch"), "{}", said.err);
    assert!(!Path::new(said.out.trim_end()).join("node_modules/by-prisma").exists());
}

/// Its counterpart to the client is committed.
#[test]
fn prisma_8_has_no_client_to_generate() {
    let lab = with_prisma("8.0.0-rc.45");
    assert!(!lab.checkout("x").join("node_modules/by-prisma").exists());
}

/// A project with a branch `x` that has other `files`, and what was `installed` for the main branch.
fn with_branch(tracked: &[(&str, &str)], files: &[(&str, &str)], installed: &[(&str, &str)]) -> Lab {
    let lab = Lab::new(&[&[(".gitignore", "node_modules\n.venv\n")], tracked].concat());
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[&[("branch", "x")], files].concat());
    lab.commit("other files");
    lab.git(&["switch", "-q", "main"]);
    wait();
    write(&lab.main, installed);
    lab
}

/// Makes a checkout for a branch, and returns it with all that a package manager was told to do there.
fn orders(lab: &Lab, manager: &str, branch: &str) -> (PathBuf, Vec<String>) {
    orders_in(&lab.main, lab, manager, &["new", branch])
}

/// The same for any command of agentree that prints a checkout.
fn orders_in(dir: &Path, lab: &Lab, manager: &str, args: &[&str]) -> (PathBuf, Vec<String>) {
    let (programs, log) = (lab.root().join("bin"), lab.root().join("orders"));
    let (unix, windows) = (format!("echo \"$@\" >> '{}'", log.display()), format!("echo %*>> \"{}\"", log.display()));
    write_program(&programs, manager, &unix, &windows);
    let said = say(lab.command(env!("CARGO_BIN_EXE_agentree"), dir).args(args).env("PATH", path_with(&programs)));
    assert!(said.code == 0 && !said.err.contains("instead of copied"), "{}", said.err);
    let orders = std::fs::read_to_string(&log).unwrap_or_default();
    write(lab.root(), &[("orders", "")]);
    // Bun gets another word where files cannot share blocks. Scripts on Windows see it in quotation marks.
    let order = |line: &str| line.replace('"', "").trim_end().trim_end_matches(" --backend=copyfile").to_owned();
    (said.out.trim_end().into(), orders.lines().map(order).collect())
}

/// Somebody's own worktree for the branch `x`.
fn own_worktree(lab: &Lab) -> PathBuf {
    let own = lab.root().join("own");
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap(), "x"]);
    own
}

/// Lets what is written from now on have a later time.
fn wait() {
    std::thread::sleep(Duration::from_millis(20));
}

const SITE: &str = if cfg!(windows) { ".venv/Lib/site-packages" } else { ".venv/lib/python3.13/site-packages" };
const PYTHON: &str = if cfg!(windows) { ".venv/Scripts/python.exe" } else { ".venv/bin/python" };

/// What an installer writes down about a Python package that comes from a directory.
fn origin(dir: &Path, is_editable: bool) -> String {
    let path = dir.to_str().unwrap().replace('\\', "/");
    format!(r#"{{"url": "file:///{}", "dir_info": {{"editable": {is_editable}}}}}"#, path.trim_start_matches('/'))
}

/// Such a package stays as it is as long as nobody installs it again, and package managers look at their records only.
#[test]
fn a_package_that_is_the_copy_of_a_directory_follows_the_branch() {
    let pnpm = "packages:\n  tax@file:libs/tax:\n    resolution: {directory: libs/tax, type: directory}\n";
    let python = "[[package]]\nname = \"tax\"\nversion = \"1.0\"\nsource = { directory = \"libs/tax\" }\n";
    let origin_file = format!("{SITE}/tax-1.0.dist-info/direct_url.json");
    let state = "node_modules/.pnpm-workspace-state-v1.json";
    let (yarn, integrity) = ("\"tax@file:./libs/tax\":\n", "node_modules/.yarn-integrity");
    for (manager, lockfile, text, record, left, order) in [
        (
            "pnpm",
            "pnpm-lock.yaml",
            pnpm,
            state,
            None,
            "install --frozen-lockfile --prefer-offline --config.confirmModulesPurge=false",
        ),
        ("yarn", "yarn.lock", yarn, integrity, Some(r#"{"lockfileEntries":{}}"#), "install --frozen-lockfile"),
        ("uv", "uv.lock", python, &origin_file, None, "sync --frozen --inexact --reinstall-package tax"),
    ] {
        let tracked = [(lockfile, text), ("libs/tax/code", "main")];
        let installed = [("node_modules/.modules.yaml", ""), (".venv/pyvenv.cfg", "")];
        let lab = with_branch(&tracked, &[("libs/tax/code", "x")], &installed);
        let yarn = r#"{"lockfileEntries": {"tax@file:./libs/tax": ""}}"#.to_owned();
        let known = if manager == "uv" { origin(&lab.main.join("libs/tax"), false) } else { yarn };
        write(&lab.main, &[(record, &known)]);
        // On Windows, environments are never copied.
        let is_copied = cfg!(unix) || manager != "uv";
        assert_eq!(orders(&lab, manager, "y").1.is_empty(), is_copied, "{manager}");
        let follows = |branch| {
            let (top, orders) = orders(&lab, manager, branch);
            orders == [order] && std::fs::read_to_string(top.join(record)).ok().as_deref() == left
        };
        assert!(follows("x"), "{manager}");
        // The main checkout has a copy of what was there before.
        wait();
        write(&lab.main, &[("libs/tax/code", "from somebody else")]);
        lab.commit("other code");
        assert!(follows("z") && read(lab.main.join(record)).contains("tax"), "{manager}");
    }
}

/// pnpm leaves what it does not know, and Yarn fails at the links that pnpm has made.
#[test]
fn packages_are_installed_from_nothing_if_the_branch_has_another_package_manager() {
    let lab = project();
    lab.git(&["switch", "-q", "-c", "x"]);
    lab.git(&["mv", "pnpm-lock.yaml", "yarn.lock"]);
    lab.commit("another package manager");
    lab.git(&["switch", "-q", "main"]);
    let (top, orders) = orders(&lab, "yarn", "x");
    assert!(orders.len() == 1 && !top.join("node_modules/a").exists());
}

/// Its first generation destroys what another one that runs at the same time is just writing to its cache.
#[test]
fn yarn_never_installs_for_two_checkouts_at_once() {
    let lab = with_branch(&[("yarn.lock", "one")], &[("yarn.lock", "two")], &[("node_modules/a/index.js", "")]);
    lab.git(&["branch", "y", "x"]);
    let (programs, busy) = (lab.root().join("bin"), lab.root().join("busy").display().to_string());
    let unix = format!("mkdir '{busy}' && sleep 0.5 && rmdir '{busy}'");
    let windows = format!("mkdir \"{busy}\" && ping -n 2 127.0.0.1 >nul && rmdir \"{busy}\"");
    write_program(&programs, "yarn", &unix, &windows);
    let path = path_with(&programs);
    std::thread::scope(|scope| {
        for branch in ["x", "y"] {
            let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
            command.args(["new", branch]).env("PATH", &path);
            scope.spawn(move || assert_eq!(say(&mut command).code, 0));
        }
    });
}

/// A package that is patched counts as installed, and another patch does not fit it.
#[test]
fn packages_are_installed_from_nothing_for_other_patches() {
    for (manager, lockfile) in [("npm", "package-lock.json"), ("bun", "bun.lock")] {
        let lockfile = (lockfile, r#"{"packages": {"node_modules/patch-package": {}}}"#);
        let patch = |text| [("patches/a+1.0.0.patch", text)];
        let installed = [("node_modules/.package-lock.json", ""), ("node_modules/a/index.js", "patched")];
        let lab = with_branch(&[&[lockfile], &patch("main")[..]].concat(), &patch("x"), &installed);
        let has_old_ones = |branch| orders(&lab, manager, branch).0.join("node_modules/a").exists();
        assert!(has_old_ones("y") && !has_old_ones("x"), "{manager}");
        // Nobody has applied this one in the main checkout yet. Bun sees that itself.
        wait();
        write(&lab.main, &patch("from somebody else"));
        lab.commit("another patch");
        assert_eq!(has_old_ones("z"), manager == "bun");
    }
}

/// Bun leaves everything that it finds.
#[test]
fn bun_installs_from_nothing_for_another_lockfile() {
    let installed = [("node_modules/a/index.js", "")];
    let lab = with_branch(&[("bun.lock", "one")], &[("bun.lock", "two")], &installed);
    let has_old_ones = |branch| orders(&lab, "bun", branch).0.join("node_modules/a/index.js").exists();
    assert!(has_old_ones("y") && !has_old_ones("x"));
    write(&lab.main, &[("bun.lock", "not committed")]);
    assert!(!has_old_ones("z"));
}

/// What is in neither lockfile was installed on purpose. On Windows, environments are never copied.
#[cfg(unix)]
#[test]
fn python_packages_that_the_branch_has_removed_are_uninstalled() {
    let toml = |name: &&str| format!("[[package]]\nname = \"{name}\"\nversion = \"1.0\"\n");
    let json = |name: &&str| format!("\"{name}\": {{}}");
    for (manager, lockfile, order) in [
        ("uv", "uv.lock", "sync --frozen --inexact"),
        ("poetry", "poetry.lock", "install --no-interaction"),
        ("pdm", "pdm.lock", "sync"),
        ("pipenv", "Pipfile.lock", "sync --dev"),
    ] {
        let list = |names: &[&str]| match manager {
            "pipenv" => format!("{{\"default\": {{{}}}}}", names.iter().map(json).collect::<Vec<_>>().join(", ")),
            _ => names.iter().map(toml).collect::<String>(),
        };
        let lab = with_branch(
            &[(lockfile, &list(&["tax", "e-mail"])), ("tools/a.py", "")],
            &[(lockfile, &list(&["tax"]))],
            &[(".venv/pyvenv.cfg", "")],
        );
        for name in ["black", "E_Mail", "tax"] {
            let (code, record) = (format!("{name}.py"), format!("{name}-1.0.dist-info/RECORD"));
            let text = format!("{code},sha256=x,1\n{record},,\n");
            write(&lab.main.join(SITE), &[(&code, ""), (&record, &text)]);
        }
        // This one comes from a directory, but not because a lockfile says so.
        let from = origin(&lab.main.join("tools"), false);
        write(&lab.main, &[(&format!("{SITE}/black-1.0.dist-info/direct_url.json"), &from)]);
        let (top, orders) = orders(&lab, manager, "x");
        assert_eq!(names_in(&top.join(SITE)), ["black-1.0.dist-info", "black.py", "tax-1.0.dist-info", "tax.py"]);
        assert_eq!((orders, names_in(&lab.main.join(SITE)).len()), (vec![order.to_owned()], 6));
    }
}

/// Only he knows what they are worth.
#[test]
fn packages_that_somebody_has_worked_with_are_only_installed() {
    let text = r#"{"packages": {"node_modules/patch-package": {}}}"#;
    for (manager, lockfile, order) in [
        ("bun", "bun.lock", "install --frozen-lockfile"),
        ("npm", "package-lock.json", "install --no-audit --no-fund --prefer-offline"),
        ("uv", "uv.lock", "sync --frozen --inexact"),
        ("yarn", "yarn.lock", "install --frozen-lockfile"),
    ] {
        let python = format!("{SITE}/tax-1.0.dist-info/RECORD");
        let package = if manager == "uv" { &python } else { "node_modules/tax/index.js" };
        let patch = "patches/tax+1.0.0.patch";
        let installed = [(".venv/pyvenv.cfg", ""), (PYTHON, ""), (package, "")];
        let lab = with_branch(&[(lockfile, text), (patch, "")], &[], &installed);
        let own = own_worktree(&lab);
        orders_in(&own, &lab, manager, &["adopt"]);
        write(&own, &[(package, "his")]);
        wait();
        write(&own, &[(lockfile, &format!("{text}\n")), (patch, "his")]);
        lab.commit_in(&own, "another patch");
        assert_eq!(orders_in(&own, &lab, manager, &["adopt"]).1, [order], "{manager}");
        assert_eq!(read(own.join(package)), "his", "{manager}");
    }
}

/// They are newer than the lockfile, so nothing is missing.
#[test]
fn packages_that_somebody_has_installed_in_his_own_worktree_stay() {
    let python = format!("{SITE}/tax-1.0.dist-info/RECORD");
    let package = "node_modules/tax/index.js";
    for (manager, lockfile, package) in
        [("bun", "bun.lock", package), ("uv", "uv.lock", &python), ("yarn", "yarn.lock", package)]
    {
        let installed = |text| [(".venv/pyvenv.cfg", ""), (PYTHON, ""), (package, text)];
        let lab = with_branch(&[(lockfile, "")], &[(lockfile, "x")], &installed("main"));
        let own = own_worktree(&lab);
        write(&own, &installed("his"));
        assert_eq!(orders_in(&own, &lab, manager, &["adopt"]).1, [""; 0], "{manager}");
        assert_eq!(read(own.join(package)), "his", "{manager}");
    }
}

/// Others would not fit them. Git names them one by one.
#[test]
fn single_packages_do_not_get_into_a_worktree_in_which_somebody_has_installed_his_own() {
    let tracked = [(".gitignore", "/node_modules/*\n!.gitkeep\n"), ("node_modules/.gitkeep", ""), ("bun.lock", "")];
    let installed = [("node_modules/a/index.js", ""), ("node_modules/b/index.js", "")];
    let lab = with_branch(&tracked, &[], &installed);
    let own = own_worktree(&lab);
    write(&own, &installed[..1]);
    assert_eq!(orders_in(&own, &lab, "bun", &["adopt"]).1, [""; 0]);
    assert_eq!(names_in(&own.join("node_modules")), [".gitkeep", "a"]);
}

/// He may have installed the first ones for another lockfile. The newer Yarn has settings and words of its own.
#[test]
fn packages_of_which_only_a_part_was_copied_are_installed() {
    let installed = [("node_modules/a/index.js", ""), ("web/node_modules/b/index.js", "")];
    let lab = with_branch(&[("yarn.lock", ""), (".yarnrc.yml", "")], &[], &installed);
    let own = own_worktree(&lab);
    write(&own, &installed[..1]);
    assert_eq!(orders_in(&own, &lab, "yarn", &["adopt"]).1, ["install --immutable"]);
    assert!(own.join("web/node_modules/b/index.js").exists());
}

/// A package manager writes into all directories of a project, and through links as well.
#[test]
fn nothing_is_installed_beside_packages_behind_a_link() {
    let lab = with_branch(&[("bun.lock", "one")], &[("bun.lock", "two")], &[("web/node_modules/a/index.js", "")]);
    let elsewhere = lab.root().join("elsewhere");
    write(&elsewhere, &[("tax/index.js", "")]);
    link(&elsewhere, &lab.main.join("node_modules"));
    assert_eq!(orders(&lab, "bun", "x").1, [""; 0]);
}

/// Bun installs from nothing, but would not make the link again.
#[test]
fn a_link_inside_of_the_project_stays_and_does_not_prevent_an_installation() {
    let lab = with_branch(&[("bun.lock", "one"), ("web/a", "")], &[("bun.lock", "two")], &[("node_modules/a/b", "")]);
    link(&lab.main.join("node_modules"), &lab.main.join("web/node_modules"));
    let (top, orders) = orders(&lab, "bun", "x");
    assert_eq!((orders.len(), top.join("node_modules/a/b").exists()), (1, false));
    assert!(top.join("web/node_modules").is_symlink());
}

/// They belong to somebody else.
#[test]
fn packages_behind_a_link_are_not_touched() {
    let lab = with_branch(&[("bun.lock", "one")], &[], &[("node_modules/tax/index.js", "")]);
    let own = own_worktree(&lab);
    orders_in(&own, &lab, "bun", &["adopt"]);
    common::delete(&own.join("node_modules"));
    link(&lab.main.join("node_modules"), &own.join("node_modules"));
    write(&own, &[("bun.lock", "two")]);
    lab.commit_in(&own, "another package");
    assert_eq!(orders_in(&own, &lab, "bun", &["adopt"]).1, [""; 0]);
    assert!(own.join("node_modules/tax/index.js").exists());
}

#[test]
fn packages_that_the_user_does_not_want_to_be_copied_are_not_installed() {
    let tracked = [("yarn.lock", "one"), ("agentree.toml", "[files]\nskip = ['node_modules']\n")];
    let lab = with_branch(&tracked, &[("yarn.lock", "two")], &[("node_modules/a/index.js", "")]);
    let (top, orders) = orders(&lab, "yarn", "x");
    assert!(orders.is_empty() && !top.join("node_modules").exists());
}

/// Otherwise nobody could repair them.
#[test]
fn packages_that_somebody_has_installed_after_a_failure_stay() {
    let lab = with_branch(&[("yarn.lock", "")], &[("yarn.lock", "x")], &[("node_modules/a", "")]);
    let programs = lab.root().join("bin");
    write_program(&programs, "yarn", "exit 1", "exit /b 1");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    command.args(["new", "x"]).env("PATH", path_with(&programs));
    let top = PathBuf::from(say(&mut command).out.trim_end());
    write(&top, &[("node_modules/his", "")]);
    let said = say(&mut command);
    assert!(said.code != 0 && top.join("node_modules/his").exists(), "{}", said.err);
}

/// They may be from extras and groups. Nobody else knows which ones are wanted.
#[cfg(unix)]
#[test]
fn a_used_checkout_gets_all_python_packages_of_the_main_checkout() {
    let record = |name: &str| format!("{SITE}/{name}-1.0.dist-info/RECORD");
    let installed = [(".venv/pyvenv.cfg", ""), (&record("mail"), ""), (&record("tax"), "")];
    for lockfile in ["one", "two"] {
        let lab = with_branch(&[("uv.lock", "one")], &[("uv.lock", lockfile)], &installed);
        let (top, _) = orders(&lab, "uv", "x");
        wait();
        common::delete(&top.join(SITE).join("mail-1.0.dist-info"));
        lab.agentree(&["rm", "x"]);
        lab.settle();
        let (top, _) = orders(&lab, "uv", "y");
        assert!(lab.slots().len() == 1 && top.join(record("mail")).exists(), "{lockfile}");
    }
}

/// The lockfile is the same, and nobody has written down from which code the last branch had its copy.
#[test]
fn a_used_checkout_gets_copies_of_directories_again() {
    let tracked = [("yarn.lock", "\"tax@file:./libs/tax\":\n"), ("libs/tax/code", "main")];
    let lab = with_branch(&tracked, &[("libs/tax/code", "x")], &[("node_modules/tax/code", "main")]);
    let programs = lab.root().join("bin");
    write_program(&programs, "yarn", "echo x > node_modules/tax/code", r"echo x>node_modules\tax\code");
    assert!(mentions(&lab, "x", "x: ready", &[("PATH", Path::new(&path_with(&programs)))]));
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let code = read(lab.checkout("y").join("node_modules/tax/code"));
    assert_eq!((lab.slots().len(), code.as_str()), (1, "main"));
}

/// Without a lockfile, nobody knows what the last branch has left there. Only caches stay.
#[test]
fn a_used_checkout_gets_packages_without_a_lockfile_again() {
    let (code, data) = ("node_modules/a/index.js", "node_modules/models/data");
    let settings = "[files]\ncache = ['node_modules/models']\n";
    let lab = with_branch(&[("agentree.toml", settings)], &[], &[(code, "main"), (data, "main")]);
    write(&lab.checkout("x"), &[(code, "x"), (data, "x"), ("node_modules/b", "")]);
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let top = lab.checkout("y");
    assert_eq!([code, data].map(|path| read(top.join(path))), ["main", "x"]);
    assert_eq!((lab.slots().len(), top.join("node_modules/b").exists()), (1, false));
}

/// uv might take what it has built from the files of another branch.
#[test]
fn whoever_must_install_packages_himself_gets_the_whole_command() {
    let sandbox = (".claude/settings.json", r#"{"sandbox": {"enabled": true}}"#);
    let lockfile = "[[package]]\nname = \"tax\"\nsource = { directory = \"libs/tax\" }\n";
    let lab = with_branch(&[("uv.lock", "one"), sandbox], &[("uv.lock", lockfile)], &[(".venv/pyvenv.cfg", "")]);
    write_program(&lab.root().join("bin"), "uv", "", "");
    let path = path_with(&lab.root().join("bin"));
    let event = serde_json::json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "x" });
    let top = PathBuf::from(lab.hook_with(&event, &[("PATH", Path::new(&path))]).out.trim_end());
    let context = lab.hook("SessionStart", &top, &[]);
    assert!(context.contains("yourself: uv sync --frozen --inexact --reinstall-package tax"), "{context}");
    // What he has installed stays when somebody else asks for the checkout.
    write(&top, &[(".venv/pyvenv.cfg", "his")]);
    assert_eq!(orders(&lab, "uv", "x").1, ["sync --frozen --inexact"]);
    assert_eq!(read(top.join(".venv/pyvenv.cfg")), "his");
}

/// Without it, npm would only compare versions, and leave a git dependency at the commit that the main checkout has.
#[test]
fn npm_can_trust_its_record_of_copied_packages() {
    let installed = [("node_modules/.package-lock.json", "{}"), ("node_modules/a/index.js", "")];
    let lab = with_branch(&[("package-lock.json", "one")], &[("package-lock.json", "two")], &installed);
    wait();
    write(&lab.main, &[("node_modules/.cache/tool", "")]);
    let (top, _) = orders(&lab, "npm", "x");
    let time = |path: &str| std::fs::metadata(top.join(path)).unwrap().modified().unwrap();
    assert!(time("node_modules/.package-lock.json") >= time("node_modules"));
}

/// A lockfile looks newer after switching to another branch and back, and Bun always writes it last. The advice to install
/// the packages in the main checkout would change nothing.
#[test]
fn an_installation_is_only_mentioned_if_something_was_missing() {
    for (manager, lockfile, place) in [("bun", "bun.lock", "node_modules"), ("uv", "uv.lock", SITE)] {
        for package in ["a-1.0.dist-info", "b-1.0.dist-info"] {
            let first = format!("{place}/a-1.0.dist-info/RECORD");
            let lab = with_branch(&[(lockfile, "\n")], &[], &[(".venv/pyvenv.cfg", ""), (&first, "")]);
            wait();
            // On Windows, an empty file would keep its time.
            write(&lab.main, &[(lockfile, "\n")]);
            let dir = format!("{place}/{package}");
            let unix = format!("mkdir -p {dir} && echo x > {dir}/new");
            let windows = format!("(if not exist {dir} mkdir {dir}) & echo x> {dir}/new").replace('/', "\\");
            let programs = lab.root().join("bin");
            write_program(&programs, manager, &unix, &windows);
            let path = path_with(&programs);
            let is_mentioned = mentions(&lab, "y", "instead of copied", &[("PATH", Path::new(&path))]);
            // On Windows, environments are never copied.
            let is_new = package.starts_with('b') && (cfg!(unix) || manager == "bun");
            assert_eq!(is_mentioned, is_new, "{manager}: {package}");
        }
    }
    // npm writes down which versions it has installed.
    let list = |version: &str| format!(r#"{{"packages": {{"node_modules/a": {{"version": "{version}"}}}}}}"#);
    let lab = with_branch(&[("package-lock.json", "")], &[], &[("node_modules/.package-lock.json", &list("1.0.0"))]);
    wait();
    write(&lab.main, &[("package-lock.json", &list("2.0.0"))]);
    lab.commit("a package in another version");
    write_program(&lab.root().join("bin"), "npm", "", "");
    let path = path_with(&lab.root().join("bin"));
    assert!(mentions(&lab, "y", "instead of copied", &[("PATH", Path::new(&path))]));
}

/// They belong to an extra that somebody has chosen in the main checkout.
#[cfg(unix)]
#[test]
fn python_packages_that_an_installation_has_left_in_another_version_are_mentioned() {
    let lockfile = |version: &str| format!("[[package]]\nname = \"tax\"\nversion = \"{version}\"\n");
    let record = format!("{SITE}/tax-1.0.dist-info");
    let installed = [(".venv/pyvenv.cfg", ""), (&format!("{record}/RECORD"), "")];
    let lab = with_branch(&[("uv.lock", &lockfile("1.0"))], &[("uv.lock", &lockfile("2.0"))], &installed);
    lab.git(&["branch", "y", "x"]);
    let programs = lab.root().join("bin");
    let path = path_with(&programs);
    let is_mentioned = |branch: &str, order: &str| {
        write_program(&programs, "uv", order, "");
        mentions(&lab, branch, "keep its versions: tax", &[("PATH", Path::new(&path))])
    };
    assert!(is_mentioned("x", "") && !is_mentioned("y", &format!("mv {record} {SITE}/tax-2.0.dist-info")));

    let lab = with_branch(&[("uv.lock", &lockfile("1.0"))], &[("uv.lock", "")], &installed);
    let own = own_worktree(&lab);
    write(&own, &installed);
    wait();
    write(&own, &[("uv.lock", "")]);
    write_program(&programs, "uv", "", "");
    let said = say(lab.command(env!("CARGO_BIN_EXE_agentree"), &own).arg("adopt").env("PATH", &path));
    assert!(said.code == 0 && !said.err.contains("keep its versions"), "the branch has no such package: {}", said.err);
}

/// Installers bring it into the environment even if Python takes everything else from the directory of the package.
#[cfg(unix)]
#[test]
fn a_module_in_an_environment_that_was_compiled_from_other_sources_is_mentioned() {
    let module = "shop/shop.cpython-313-darwin.so";
    let [record, source] = ["RECORD", "direct_url.json"].map(|name| format!("{SITE}/shop-1.0.dist-info/{name}"));
    for (lockfile, is_editable) in [("uv.lock", true), ("no-lockfile", false)] {
        let installed =
            [(".venv/pyvenv.cfg", ""), (&format!("{SITE}/{module}"), ""), (&record, &format!("{module},,"))];
        let lab = with_branch(&[(lockfile, ""), ("src/lib.rs", "main")], &[("src/lib.rs", "x")], &installed);
        write(&lab.main, &[(&source, &origin(&lab.main, is_editable))]);
        lab.git(&["branch", "y"]);
        write(&lab.main, &[("README.md", "")]);
        lab.commit("no source");
        let is_mentioned = |branch: &str| {
            let is_mentioned = mentions(&lab, branch, "if in doubt, build it again: .venv", &[]);
            lab.agentree(&["rm", branch]);
            lab.settle();
            is_mentioned
        };
        assert_eq!(["x", "x", "y"].map(is_mentioned), [true, true, false], "{lockfile}");
        assert_eq!(lab.slots().len(), 1, "it was a used checkout");
    }
}

/// Whether agentree says something when it makes a checkout with these variables.
fn mentions(lab: &Lab, branch: &str, text: &str, variables: &[(&str, &Path)]) -> bool {
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    let said = say(command.args(["new", branch]).envs(variables.iter().copied()));
    assert_eq!(said.code, 0, "{}", said.err);
    said.err.contains(text)
}

#[test]
fn an_environment_elsewhere_with_packages_from_the_main_checkout_is_mentioned() {
    let lab = project();
    let environment = lab.root().join("env");
    let place = if cfg!(windows) { "Lib/site-packages" } else { "lib/python3.13/site-packages" };
    let install_from = |dir: &Path| write(&environment.join(place), &[("shop.pth", &dir.to_string_lossy())]);
    let is_mentioned = |branch| mentions(&lab, branch, "code of the main checkout", &[("VIRTUAL_ENV", &environment)]);
    install_from(&lab.root().join("elsewhere"));
    assert!(!is_mentioned("x"));
    install_from(&real(&lab.main).join("src"));
    assert!(is_mentioned("y"));
}

#[test]
fn modules_that_maven_has_installed_from_the_main_checkout_are_mentioned() {
    let lab = project();
    let base = "<parent><groupId>org.base</groupId><artifactId>base</artifactId></parent>";
    let own = "<groupId>com.example</groupId><artifactId>shop</artifactId><modules><module>server</module></modules>";
    write(&lab.main, &[("pom.xml", &format!("<project>{base}{own}</project>"))]);
    lab.commit("modules");
    let home = lab.root().join("user");
    let is_mentioned = |branch| mentions(&lab, branch, "mvn verify", &[("HOME", &home), ("USERPROFILE", &home)]);
    assert!(!is_mentioned("x"));
    write(&home, &[(".m2/repository/com/example/shop/maven-metadata-local.xml", "")]);
    assert!(is_mentioned("y"));
}

#[test]
fn a_go_work_above_that_lists_the_main_checkout_is_mentioned() {
    let lab = project();
    let main = real(&lab.main);
    let list =
        |name: &str| write(main.parent().unwrap(), &[("go.work", &format!("go 1.24\n\nuse (\n\t./{name}\n)\n"))]);
    let is_mentioned = |branch, setting| mentions(&lab, branch, "GOWORK=off", &[("GOWORK", Path::new(setting))]);
    list("elsewhere");
    assert!(!is_mentioned("x", ""));
    list(main.file_name().unwrap().to_str().unwrap());
    assert!(is_mentioned("y", ""));
    assert!(!is_mentioned("z", "off"));
}
