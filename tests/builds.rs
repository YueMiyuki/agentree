//! What was built in the main checkout must be used where it is right, and nowhere else.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, library, link, names_in, read, say, write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn manifest(name: &str, more: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
}

/// Writes the source text of a crate, as the build scripts of many packages do.
const GENERATOR: &str = r#"
    fn main() {
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::write(out + "/word.rs", "pub const WORD: &str = \"main\";").unwrap();
        println!("cargo:rerun-if-changed=build.rs");
    }"#;

/// A workspace whose program prints where it was compiled and what a library says.
fn workspace() -> Lab {
    let member = |name: &str, more: &str| manifest(name, &format!("[dependencies]\n{more}"));
    let lab = Lab::new(&[
        (".gitignore", "target\n"),
        ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"word\", \"place\"]\nresolver = \"2\"\n"),
        ("app/Cargo.toml", &member("app", "word = { path = \"../word\" }\nplace = { path = \"../place\" }\n")),
        ("app/src/main.rs", "fn main() { println!(\"{} {}\", word::WORD, place::PLACE); }\n"),
        ("word/Cargo.toml", &member("word", "")),
        ("word/build.rs", GENERATOR),
        ("word/src/lib.rs", "include!(concat!(env!(\"OUT_DIR\"), \"/word.rs\"));\n"),
        // The files of such a library are named in another way.
        ("place/Cargo.toml", &member("place", "[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n")),
        ("place/src/lib.rs", "pub const PLACE: &str = env!(\"CARGO_MANIFEST_DIR\");\n"),
    ]);
    cargo(&lab, &lab.main, &["generate-lockfile"]);
    lab.commit("lockfile");
    cargo(&lab, &lab.main, &["build"]);
    lab
}

fn cargo(lab: &Lab, dir: &Path, args: &[&str]) -> Said {
    let mut command = lab.command(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()), dir);
    let ours = |name: &str| name.starts_with("CARGO") && !["CARGO_HOME"].contains(&name) || name == "RUSTFLAGS";
    for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(ours)) {
        command.env_remove(name);
    }
    let said = say(command.args(args).arg("--offline"));
    assert_eq!(said.code, 0, "cargo {args:?} in {}: {}", dir.display(), said.err);
    said
}

/// What the program prints, and which packages were compiled for that.
fn run(lab: &Lab, top: &Path) -> (String, Vec<String>) {
    let said = cargo(lab, top, &["run"]);
    let compiled = said.err.lines().filter_map(|line| line.trim_start().strip_prefix("Compiling "));
    let mut names: Vec<String> = compiled.map(|rest| rest.split(' ').next().unwrap().to_owned()).collect();
    names.sort();
    (said.out.trim_end().to_owned(), names)
}

/// What the program must print in a checkout.
fn right(word: &str, top: &Path) -> String {
    format!("{word} {}", top.join("place").display())
}

#[test]
fn only_crates_that_contain_their_path_are_compiled_again() {
    let lab = workspace();
    let top = lab.checkout("x");
    assert_eq!(run(&lab, &top), (right("main", &top), vec!["app".into(), "place".into()]));
    assert_eq!(run(&lab, &top).1, [""; 0]);
}

#[test]
fn build_directories_inside_of_the_usual_one_are_repaired() {
    let lab = workspace();
    let versions = cargo(&lab, &lab.main, &["-vV"]).out;
    let host = versions.lines().find_map(|line| line.strip_prefix("host: ")).unwrap();
    let ways = [&["run", "--target-dir", "target/a"][..], &["run", "--target-dir", "target/b", "--target", host]];
    for args in ways {
        cargo(&lab, &lab.main, args);
    }
    let top = lab.checkout("x");
    for args in ways {
        assert_eq!(cargo(&lab, &top, args).out.trim_end(), right("main", &top));
    }
}

#[test]
fn what_a_build_has_left_that_was_interrupted_is_repaired() {
    let lab = workspace();
    // Cargo writes this at the end.
    std::fs::remove_file(lab.main.join("target/.rustc_info.json")).unwrap();
    let top = lab.checkout("x");
    assert_eq!(run(&lab, &top).0, right("main", &top));
}

#[test]
fn a_branch_is_built_from_its_own_files() {
    let lab = workspace();
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &[("word/src/lib.rs", "pub const WORD: &str = \"side\";\n")]);
    lab.commit("side");
    lab.git(&["switch", "-q", "main"]);
    cargo(&lab, &lab.main, &["build"]);
    let top = lab.checkout("other");
    assert_eq!(run(&lab, &top).0, right("side", &top));
    assert_eq!(run(&lab, &lab.main), (right("main", &lab.main), Vec::new()));
}

#[test]
fn an_edit_in_a_checkout_takes_effect_there_alone() {
    let lab = workspace();
    let top = lab.checkout("x");
    // The new text has the same length, so that only the time can tell.
    write(&top, &[("word/src/lib.rs", "pub const WORD: &str = \"edit\";\n")]);
    assert_eq!(run(&lab, &top).0, right("edit", &top));
    assert_eq!(run(&lab, &lab.main), (right("main", &lab.main), Vec::new()));
}

#[test]
fn a_used_checkout_is_right_for_the_next_branch() {
    let lab = workspace();
    let first = lab.checkout("first");
    write(&first, &[("word/src/lib.rs", "pub const WORD: &str = \"work\";\n")]);
    lab.commit_in(&first, "work");
    assert_eq!(run(&lab, &first).0, right("work", &first));
    lab.agentree(&["rm", "first"]);
    lab.settle();
    let second = lab.checkout("second");
    assert_eq!(lab.slots().len(), 1, "the checkout was not used again");
    assert_eq!(run(&lab, &second).0, right("main", &second));
    lab.verify();
}

/// A program that prints "main", and a checkout in which it prints "branch". Cargo builds in `target`.
fn with_target(target: &str) -> (Lab, PathBuf) {
    let program = |word: &str| format!("fn main() {{ print!(\"{word}\"); }}\n");
    let lab = Lab::new(&[
        (".gitignore", ".cache\n*.o\nvar\n"),
        (".cargo/config.toml", &format!("[build]\ntarget-dir = \"{target}\"\n")),
        ("Cargo.toml", &manifest("app", "")),
        ("src/main.rs", &program("main")),
    ]);
    cargo(&lab, &lab.main, &["generate-lockfile"]);
    lab.commit("lockfile");
    let top = lab.checkout("first");
    write(&top, &[("src/main.rs", &program("branch"))]);
    lab.commit_in(&top, "branch");
    (lab, top)
}

/// Cargo looks for files that are newer than what it has built. That of the branch is older here.
#[test]
fn what_cargo_has_built_anywhere_in_the_main_checkout_is_not_taken_for_that_of_a_used_one() {
    for (target, has_objects) in [(".cache/cargo", false), ("var/tmp/cargo", false), ("var/tmp/cargo", true)] {
        let (lab, first) = with_target(target);
        if has_objects {
            write(&first, &[("a.o", "")]);
        }
        lab.git(&["branch", "second", "first"]);
        lab.agentree(&["rm", "first"]);
        lab.settle();
        cargo(&lab, &lab.main, &["build"]);
        let second = lab.checkout("second");
        assert_eq!((lab.slots().len(), &*run(&lab, &second).0), (1, "branch"), "{target} {has_objects}");
    }
}

/// Because of the object, files could get the times that they have in the main checkout.
#[test]
fn what_cargo_has_built_anywhere_in_a_used_checkout_is_not_taken_for_that_of_the_next_branch() {
    let (lab, first) = with_target(".cache/cargo");
    assert_eq!(run(&lab, &first).0, "branch");
    lab.agentree(&["rm", "first"]);
    lab.settle();
    write(&lab.main, &[("a.o", "")]);
    let second = lab.checkout("second");
    assert_eq!((lab.slots().len(), &*run(&lab, &second).0), (1, "main"));
}

/// A program of one package that uses macros. These do what macros for migrations and for test cases do: `texts` puts
/// all files of a directory into the program, of which the compiler only gets to know those that are there, and `path`
/// the full path of a file, of which it gets to know nothing.
fn with_macros(files: &[(&str, &str)]) -> Lab {
    let macros = r#"
        use proc_macro::TokenStream;
        fn full(path: TokenStream) -> std::path::PathBuf {
            let package = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            std::path::Path::new(&package).join(path.to_string().trim_matches('"')).canonicalize().unwrap()
        }
        #[proc_macro]
        pub fn texts(dir: TokenStream) -> TokenStream {
            let mut files: Vec<_> = std::fs::read_dir(full(dir)).unwrap().map(|file| file.unwrap().path()).collect();
            files.sort();
            let texts: String = files.iter().map(|file| format!("include_str!({file:?}),")).collect();
            format!("concat!({texts})").parse().unwrap()
        }
        #[proc_macro]
        pub fn path(file: TokenStream) -> TokenStream {
            format!("{:?}", full(file)).parse().unwrap()
        }"#;
    let lab = Lab::new(&[
        (".gitignore", ".cache\ntarget\nvar\n"),
        ("Cargo.toml", "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n"),
        ("app/Cargo.toml", &manifest("app", "[dependencies]\nmacros = { path = \"../../macros\" }\n")),
    ]);
    let of_macros = manifest("macros", "[lib]\nproc-macro = true\n");
    write(lab.root(), &[("macros/Cargo.toml", &of_macros), ("macros/src/lib.rs", macros)]);
    write(&lab.main, files);
    cargo(&lab, &lab.main, &["build"]);
    lab.commit("files");
    lab
}

/// What the program prints in the checkout of a branch that has one more file, if Cargo builds in `target`.
fn with_another(path: &str, target: &str) -> String {
    let lab = with_macros(&[
        (".cargo/config.toml", &format!("[build]\ntarget-dir = \"{target}\"\n")),
        (
            "app/src/main.rs",
            "fn main() { print!(\"{}{}\", macros::texts!(\"own\"), macros::texts!(\"../shared\")); }\n",
        ),
        ("app/own/1.sql", "one "),
        ("app/own/2.sql", "two "),
        ("app/own/3.sql", "three "),
        ("shared/1.sql", "shared "),
    ]);
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &[(path, "more ")]);
    lab.commit("more");
    lab.git(&["switch", "-q", "main"]);
    run(&lab, &lab.checkout("other")).0
}

#[test]
fn a_new_file_in_a_directory_that_a_macro_reads_is_compiled_in() {
    assert_eq!(with_another("app/own/4.sql", "target"), "one two three more shared");
}

#[test]
fn a_new_file_is_compiled_in_wherever_the_build_directory_is() {
    for target in [".cache/cargo", "var/tmp/cargo"] {
        assert_eq!(with_another("app/own/4.sql", target), "one two three more shared", "{target}");
    }
}

#[test]
fn a_new_file_in_a_directory_that_a_macro_reads_outside_of_the_package_is_compiled_in() {
    assert_eq!(with_another("shared/2.sql", "target"), "one two three shared more");
}

#[test]
fn a_test_case_that_looks_like_a_source_is_read_in_the_checkout() {
    let main = "fn main() { print!(\"{}\", std::fs::read_to_string(macros::path!(\"cases/a.rs\")).unwrap()); }\n";
    let lab = with_macros(&[("app/src/main.rs", main), ("app/cases/a.rs", "main\n")]);
    let top = lab.checkout("x");
    write(&top, &[("app/cases/a.rs", "edit\n")]);
    assert_eq!(run(&lab, &top).0, "edit");
}

/// The first path is only in what the compiler has written about the library, and the second one in its code. That for
/// link-time optimization is of another kind. The program is compiled again in any case.
#[test]
fn a_library_with_a_path_in_it_is_compiled_again() {
    let library = r#"
        pub const FIRST: &str = macros::path!("first.txt");
        #[inline(never)]
        pub fn second() -> &'static str { macros::path!("second.txt") }"#;
    let main = r#"
        fn main() {
            let read = |path: &str| std::fs::read_to_string(path).unwrap();
            print!("{}{}{}", read(paths::FIRST), read(paths::second()), &env!("CARGO_MANIFEST_DIR")[..0]);
        }"#;
    for profile in ["", "[profile.dev]\nlto = true\n"] {
        let lab = with_macros(&[
            ("Cargo.toml", &format!("[workspace]\nmembers = [\"app\", \"paths\"]\nresolver = \"2\"\n{profile}")),
            ("app/Cargo.toml", &manifest("app", "[dependencies]\npaths = { path = \"../paths\" }\n")),
            ("app/src/main.rs", main),
            ("paths/Cargo.toml", &manifest("paths", "[dependencies]\nmacros = { path = \"../../macros\" }\n")),
            ("paths/src/lib.rs", library),
            ("paths/first.txt", "main "),
            ("paths/second.txt", "main"),
        ]);
        let top = lab.checkout("x");
        write(&top, &[("paths/first.txt", "edit "), ("paths/second.txt", "edit")]);
        assert_eq!(run(&lab, &top).0, "edit edit", "{profile}");
    }
}

/// Without special rights, nobody can make links on Windows.
#[cfg(unix)]
#[test]
fn a_link_that_a_build_script_has_made_leads_to_the_own_files() {
    let build = r#"
        fn main() {
            let (package, out) = (std::env::var("CARGO_MANIFEST_DIR").unwrap(), std::env::var("OUT_DIR").unwrap());
            let _ = std::os::unix::fs::symlink(format!("{package}/assets"), format!("{out}/assets"));
            println!("cargo:rerun-if-changed=build.rs");
        }"#;
    let main = r#"
        fn main() {
            print!("{}", std::fs::read_to_string(concat!(env!("OUT_DIR"), "/assets/name.txt")).unwrap());
        }"#;
    let lab = Lab::new(&[
        (".gitignore", "target\n"),
        ("Cargo.toml", &manifest("app", "")),
        ("build.rs", build),
        ("src/main.rs", main),
        ("assets/name.txt", "main"),
    ]);
    cargo(&lab, &lab.main, &["build"]);
    lab.commit("lockfile");
    for name in ["first", "second"] {
        let top = lab.checkout(name);
        write(&top, &[("assets/name.txt", name)]);
        assert_eq!(run(&lab, &top).0, name);
        lab.commit_in(&top, "name");
        lab.agentree(&["rm", name]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1, "the checkout was not used again");
}

#[test]
fn a_build_script_that_has_written_its_path_runs_again() {
    let build = r#"
        fn main() {
            let (package, out) = (std::env::var("CARGO_MANIFEST_DIR").unwrap(), std::env::var("OUT_DIR").unwrap());
            std::fs::write(format!("{out}/place"), format!("{package}\0")).unwrap();
            println!("cargo:rerun-if-changed=build.rs");
        }"#;
    let main = r#"
        fn main() {
            let place = include_bytes!(concat!(env!("OUT_DIR"), "/place"));
            print!("{}", std::str::from_utf8(place).unwrap().trim_end_matches('\0'));
        }"#;
    let manifest = manifest("app", "");
    let lab =
        Lab::new(&[(".gitignore", "target\n"), ("Cargo.toml", &manifest), ("build.rs", build), ("src/main.rs", main)]);
    cargo(&lab, &lab.main, &["build"]);
    lab.commit("lockfile");
    let top = lab.checkout("x");
    assert_eq!(run(&lab, &top), (top.display().to_string(), vec!["app".into()]));
    assert_eq!(run(&lab, &top).1, [""; 0]);
}

#[test]
fn an_edit_of_a_file_outside_of_the_workspace_takes_effect() {
    let lab = Lab::new(&[
        (".gitignore", "target\n"),
        ("backend/Cargo.toml", &manifest("app", "")),
        ("backend/src/main.rs", "fn main() { print!(\"{}\", include_str!(\"../../shared/price.txt\")); }\n"),
        ("shared/price.txt", "100\n"),
    ]);
    cargo(&lab, &lab.main.join("backend"), &["build"]);
    lab.commit("lockfile");
    let top = lab.checkout("x");
    assert_eq!(run(&lab, &top.join("backend")).0, "100");
    write(&top, &[("shared/price.txt", "300\n")]);
    assert_eq!(run(&lab, &top.join("backend")).0, "300");
}

#[test]
fn a_build_directory_that_all_checkouts_use_is_replaced_by_one_for_each() {
    let main = "fn main() { print!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n";
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), ("src/main.rs", main)]);
    write(lab.root(), &[(".cargo/config.toml", "[build]\ntarget-dir = \"shared\"\n")]);
    cargo(&lab, &lab.main, &["build"]);
    lab.commit("lockfile");
    let said = lab.agentree(&["new", "x"]);
    let shared = lab.root().join("shared");
    assert!(said.err.contains(&format!("Cargo builds all checkouts in {}", shared.display())), "{}", said.err);
    let top = PathBuf::from(said.out.trim_end());
    let program = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let said = lab.agentree(&["run", "x", "--", &program, "run", "--quiet", "--offline"]);
    assert_eq!(said.out, top.display().to_string());
    // The repository does not say that git should ignore it.
    assert_eq!((top.join("target/debug").is_dir(), &*lab.git_in(&top, &["status", "--porcelain"])), (true, ""));
    assert_eq!(run(&lab, &lab.main), (lab.main.display().to_string(), Vec::new()));
}

/// Cargo marks a directory as its own at the end of the first build, which somebody may have interrupted.
#[test]
fn what_was_built_in_a_directory_that_we_have_made_is_repaired_for_the_next_branch() {
    let main = "fn main() { print!(\"{}\", env!(\"CARGO_MANIFEST_DIR\")); }\n";
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), ("src/main.rs", main)]);
    cargo(&lab, &lab.main, &["generate-lockfile"]);
    lab.commit("lockfile");
    let top = lab.checkout("x");
    cargo(&lab, &top, &["build"]);
    std::fs::remove_file(top.join("target/.rustc_info.json")).unwrap();
    // It is nobody's work.
    assert!(!lab.agentree(&["rm", "x"]).err.contains("kept"));
    lab.settle();
    let next = lab.checkout("y");
    assert_eq!((lab.slots().len(), run(&lab, &next).0), (1, next.display().to_string()));
}

/// The shell in which somebody builds need not be the one in which the checkout was made.
#[test]
fn a_build_directory_that_the_project_does_not_ignore_is_hidden_only_in_the_checkout() {
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), ("src/main.rs", "fn main() {}\n")]);
    let top = lab.checkout("x");
    let shown = |top: &Path| {
        write(top, &[("target/esp32/memory.x", "")]);
        lab.git_in(top, &["status", "--porcelain"])
    };
    assert_eq!([shown(&top), shown(&lab.main)], ["", "?? target/"]);
}

/// The branch before had nothing there, so the checkout has a build directory that git ignores.
#[test]
fn a_used_checkout_does_not_hide_what_somebody_adds_to_files_of_the_next_branch() {
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), ("src/main.rs", "fn main() {}\n")]);
    branch_with(&lab, "embedded", &[("target/stm32/memory.x", "")]);
    lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let top = lab.checkout("embedded");
    write(&top, &[("target/esp32/memory.x", "")]);
    assert_eq!((lab.slots().len(), &*lab.git_in(&top, &["status", "--porcelain"])), (1, "?? target/esp32/"));
}

#[test]
fn files_that_somebody_has_put_beside_a_crate_are_neither_hidden_nor_built_among() {
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), ("src/main.rs", "fn main() {}\n")]);
    let top = lab.root().join("own");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    write(&top, &[("target/esp32/memory.x", "")]);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? target/");
    let variables = agentree_with(&lab, &top, &["env"], &lab.root().join("common")).out;
    assert!(!variables.contains("CARGO"), "{variables}");
}

/// Somebody may need the space elsewhere.
#[test]
fn nothing_is_written_behind_a_link_to_a_crate_or_to_its_build_directory() {
    for place in ["core", "core/target"] {
        let files = [("core/Cargo.toml", &*manifest("core", "")), ("core/Cargo.lock", ""), (".gitignore", "target\n")];
        let lab = Lab::new(&files);
        let (top, disk) = (lab.root().join("own"), lab.root().join("disk"));
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
        std::fs::create_dir_all(top.join(place)).unwrap();
        std::fs::rename(top.join(place), &disk).unwrap();
        link(&disk, &top.join(place));
        let before = names_in(&disk);
        lab.agentree(&["adopt", top.to_str().unwrap()]);
        assert_eq!(names_in(&disk), before, "{place}");
    }
}

/// Runs agentree in a shell in which a variable says where Cargo builds.
fn agentree_with(lab: &Lab, dir: &Path, args: &[&str], target: &Path) -> Said {
    say(lab.command(env!("CARGO_BIN_EXE_agentree"), dir).args(args).env("CARGO_TARGET_DIR", target))
}

/// A checkout of a repository with these files, and what is said about it. The user builds everything in one directory.
fn with_common(files: &[(&str, &str)]) -> (Lab, PathBuf, String) {
    let lab = Lab::new(files);
    write(lab.root(), &[(".cargo/config.toml", "[build]\ntarget-dir = \"common\"\n")]);
    let said = lab.agentree(&["new", "x"]);
    (lab, said.out.trim_end().into(), said.err)
}

#[test]
fn a_checkout_gets_a_build_directory_of_its_own_whoever_makes_it() {
    let files = [("api/Cargo.toml", &*manifest("app", "")), ("api/Cargo.lock", ""), (".gitignore", "target\n")];
    let lab = Lab::new(&files);
    let own = |top: &Path| top.join("api").join("target");
    // An editor does not have the variables of a shell, and a shell may have those of another checkout.
    let first = lab.checkout("first");
    let second = agentree_with(&lab, &lab.main, &["new", "second"], &own(&first)).out;
    for top in [&*first, Path::new(second.trim_end())] {
        let variables = agentree_with(&lab, top, &["env"], &lab.root().join("common")).out;
        assert!(variables.contains(&*own(top).to_string_lossy()), "{variables}");
    }
}

#[test]
fn a_build_directory_that_all_checkouts_use_is_named_to_whoever_makes_one() {
    let (lab, first, _) = with_common(&[("Cargo.toml", &manifest("app", "")), (".gitignore", "target\n")]);
    let named = |place: &Path| format!("Cargo builds all checkouts in {}, ", place.display());
    // In a shell for the first one, the variable does not say what others have.
    let said = agentree_with(&lab, &lab.main, &["new", "second"], &first.join("target")).err;
    assert!(said.contains(&named(&lab.root().join("common"))), "{said}");
    let other = lab.root().join("other");
    let said = agentree_with(&lab, &lab.main, &["new", "third"], &other).err;
    assert!(said.contains(&named(&other)), "{said}");
}

#[test]
fn a_directory_with_tracked_files_does_not_become_a_build_directory() {
    let (lab, top, said) = with_common(&[("Cargo.toml", &manifest("app", "")), ("target/stm32/memory.x", "")]);
    assert!(said.contains("set CARGO_TARGET_DIR to a directory of its own before you build this one"), "{said}");
    write(&top, &[("target/esp32/memory.x", "")]);
    assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "?? target/esp32/");
}

/// The shell knows the project by a path with a link in it.
#[test]
fn a_build_directory_in_a_checkout_is_not_for_all_whatever_path_leads_there() {
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), (".gitignore", "target\n")]);
    let alias = lab.root().join("alias");
    link(lab.root(), &alias);
    let there = |top: &Path| alias.join(top.file_name().unwrap());
    let said = agentree_with(&lab, &lab.main, &["new", "x"], &there(&lab.main).join("target"));
    assert!(!said.err.contains("Cargo"), "{}", said.err);
    let top = Path::new(said.out.trim_end());
    let variables = agentree_with(&lab, top, &["env"], &there(top).join("other")).out;
    assert!(!variables.contains("CARGO"), "{variables}");
}

/// Every checkout has another directory at this path.
#[test]
fn a_variable_with_a_relative_path_counts_more_than_the_settings_of_cargo() {
    let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), (".gitignore", "target\n")]);
    write(lab.root(), &[(".cargo/config.toml", "build.target-dir = \"common\"\n")]);
    std::fs::create_dir(lab.main.join("target")).unwrap();
    let said = agentree_with(&lab, &lab.main, &["new", "x"], Path::new("target"));
    assert!(!said.err.contains("Cargo"), "{}", said.err);
}

#[test]
fn a_build_directory_that_the_settings_for_agentree_name_counts() {
    let settings = ("agentree.toml", "[env]\nCARGO_TARGET_DIR = \"own\"\n");
    let (lab, top, said) = with_common(&[("Cargo.toml", &manifest("app", "")), settings]);
    assert!(!said.contains("Cargo"), "{said}");
    assert!(lab.agentree_in(&top, &["env"]).out.contains("'own'"));
}

#[test]
fn a_crate_that_nobody_builds_does_not_get_a_build_directory() {
    let (lab, _, said) = with_common(&[("package.json", "{}"), ("test/rust/Cargo.toml", &manifest("case", ""))]);
    assert!(!said.contains("Cargo"), "{said}");
    assert!(!read(lab.main.join(".git/info/exclude")).contains("test/rust"));
}

#[test]
fn a_crate_that_a_sparse_worktree_leaves_out_does_not_get_a_build_directory() {
    let lab = Lab::new(&[("web/a.txt", ""), ("core/Cargo.toml", &manifest("core", "")), ("core/Cargo.lock", "")]);
    let top = lab.root().join("own");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
    lab.git_in(&top, &["sparse-checkout", "set", "--cone", "web"]);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(names_in(&top), [".git", "web"]);
}

/// If the lockfile is not in git, only the main checkout has it.
#[test]
fn a_crate_that_somebody_has_built_gets_a_build_directory() {
    let lab = Lab::new(&[("package.json", "{}"), ("core/Cargo.toml", &manifest("core", ""))]);
    write(&lab.main, &[("core/Cargo.lock", "")]);
    let variables = agentree_with(&lab, &lab.checkout("x"), &["env"], &lab.root().join("common")).out;
    assert!(variables.contains(&*Path::new("core").join("target").to_string_lossy()), "{variables}");
}

#[test]
fn a_build_directory_of_one_workspace_among_several_is_only_named() {
    let lab = Lab::new(&[
        (".gitignore", "target\n"),
        ("a/Cargo.toml", &manifest("a", "")),
        ("a/Cargo.lock", ""),
        ("b/.cargo/config.toml", "[build]\ntarget-dir = \"../../common\"\n"),
        ("b/Cargo.toml", &manifest("b", "")),
        ("b/Cargo.lock", ""),
    ]);
    let said = lab.agentree(&["new", "x"]);
    assert!(said.err.contains("set CARGO_TARGET_DIR to a directory of its own before you build b"), "{}", said.err);
    // The user does that.
    let own = lab.root().join("own");
    let variables = agentree_with(&lab, Path::new(said.out.trim_end()), &["env"], &own).out;
    assert!(!variables.contains("CARGO"), "{variables}");
}

#[test]
fn a_build_directory_in_the_settings_for_direnv_is_named_if_it_is_the_same_for_all() {
    let said = |place: &str| {
        let text = format!("export CARGO_TARGET_DIR={place}\n");
        let lab = Lab::new(&[("Cargo.toml", &manifest("app", "")), (".gitignore", "target\n"), (".envrc", &text)]);
        // This is what a shell in the main checkout has.
        agentree_with(&lab, &lab.main, &["new", "x"], &lab.root().join("shop-target")).err
    };
    let common = std::env::home_dir().unwrap().join("common");
    let named = said("$HOME/common");
    assert!(named.contains(&format!("Cargo builds all checkouts in {}", common.display())), "{named}");
    let own = said("../$(basename $PWD)-target");
    assert!(!own.contains("Cargo"), "{own}");
}

/// What `agentree new` says with these `settings` about a link at `place` in the main checkout to a directory with these
/// `files`, and whether the checkout has it, too. Beside the link are directories in which Cargo builds.
fn with_link(settings: &str, place: &str, files: &[&str]) -> (String, bool) {
    let lab = Lab::new(&[(".gitignore", "target\n"), ("agentree.toml", settings)]);
    let disk = lab.root().join("disk");
    std::fs::create_dir(&disk).unwrap();
    write(&disk, &files.iter().map(|name| (*name, "")).collect::<Vec<_>>());
    if place != "target" {
        write(&lab.main, &[("target/.rustc_info.json", ""), ("target/debug/.cargo-lock", ""), ("target/arm/a", "")]);
    }
    link(&disk, &lab.main.join(place));
    let said = lab.agentree(&["new", "x"]);
    files.iter().for_each(|name| assert!(disk.join(name).exists(), "{place}: {name}"));
    (said.err.replace('\\', "/"), Path::new(said.out.trim_end()).join(place).exists())
}

#[test]
fn a_link_to_a_build_directory_is_not_taken_over() {
    for (place, files) in [
        ("target", &[".rustc_info.json"][..]),
        ("target/arm64", &["debug/.cargo-lock"]),
        ("target/arm/debug", &[".cargo-lock"]),
        ("target/debug/deps", &["app-0123456789abcdef"]),
        ("target/debug/examples", &["demo", "demo.d"]),
        // Cargo has not built there yet.
        ("target/release", &[]),
        ("target/doc", &["app/index.html"]),
    ] {
        let (said, is_there) = with_link("", place, files);
        assert!(said.contains(&format!("would build into the directory behind this link: {place}")), "{said}");
        assert!(!is_there, "{place}");
    }
}

#[test]
fn what_a_link_in_a_used_build_directory_leads_to_is_not_deleted() {
    for settings in ["", "reuse-paths = true\n"] {
        let lab = Lab::new(&[(".gitignore", "target\n"), ("agentree.toml", settings)]);
        let (top, disk) = (lab.checkout("x"), lab.root().join("disk"));
        write(&top, &[("target/.rustc_info.json", ""), ("target/debug/.cargo-lock", "")]);
        write(&disk, &[("demo", ""), ("demo.d", "")]);
        link(&disk, &top.join("target/debug/examples"));
        lab.agentree(&["rm", "x"]);
        lab.settle();
        assert_eq!(names_in(&disk), ["demo", "demo.d"], "{settings}");
    }
}

#[test]
fn a_link_in_a_build_directory_behind_which_cargo_does_not_build_is_shared() {
    let (said, is_there) = with_link("", "target/criterion", &["report/index.html"]);
    assert!(
        said.contains("shared with all checkouts, because it is a link that leads out: target/criterion"),
        "{said}"
    );
    assert!(is_there);
}

#[test]
fn a_link_to_a_build_directory_is_taken_over_if_the_settings_name_it() {
    let settings = "[files]\nshare = [\"target/release\"]\n";
    let (said, is_there) = with_link(settings, "target/release", &[".cargo-lock"]);
    assert!(is_there && !said.contains("link"), "{said}");
}

#[test]
fn what_is_shared_inside_of_a_build_directory_is_linked() {
    let config = ("agentree.toml", "[files]\nshare = [\"target/models\"]\n");
    let lab = Lab::new(&[(".gitignore", "target\n"), config]);
    write(&lab.main, &[("target/.rustc_info.json", ""), ("target/models/base", "weights")]);
    assert_eq!(read(lab.checkout("x").join("target/models/base")), "weights");
}

/// A repository of two packages. The second one depends on the first one, and both were built.
fn packages() -> Lab {
    let lab = Lab::new(&[
        (".gitignore", "dist\nnode_modules\n.env\n"),
        ("package.json", r#"{"private": true, "workspaces": ["packages/*"]}"#),
        ("packages/ui/package.json", r#"{"name": "@shop/ui"}"#),
        ("packages/ui/src/index.ts", "export const a = 1\n"),
        ("packages/web/package.json", r#"{"name": "web", "dependencies": {"@shop/ui": "*"}}"#),
        ("packages/web/src/index.ts", "import '@shop/ui'\n"),
        ("packages/docs/package.json", r#"{"name": "docs"}"#),
        ("packages/docs/src/index.ts", "1\n"),
    ]);
    let scope = lab.main.join("node_modules/@shop");
    std::fs::create_dir_all(&scope).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../../packages/ui", scope.join("ui")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(r"..\..\packages\ui", scope.join("ui")).unwrap();
    build(&lab);
    lab
}

/// Builds these packages.
fn build(lab: &Lab) {
    // Results must be newer than their sources.
    wait();
    for name in ["ui", "web", "docs"] {
        write(&lab.main, &[(&format!("packages/{name}/dist/index.js"), "built\n")]);
    }
}

/// Settings that are different in every checkout and become part of what is built.
const ADDRESS: &str = "PORT=3000\nPUBLIC_URL=http://localhost:3000\n";

/// The packages of a checkout that have build results.
fn built(top: &Path) -> Vec<String> {
    let mut names = names_in(&top.join("packages"));
    names.retain(|name| top.join("packages").join(name).join("dist/index.js").exists());
    names
}

#[test]
fn build_results_are_copied_if_the_files_are_the_same() {
    let lab = packages();
    assert_eq!(built(&lab.checkout("x")), ["docs", "ui", "web"]);
}

#[test]
fn build_results_of_other_files_are_left_out_with_all_that_depend_on_them() {
    let lab = packages();
    lab.git(&["branch", "other"]);
    let other = lab.checkout("other");
    write(&other, &[("packages/ui/src/index.ts", "export const a = 2\n")]);
    lab.commit_in(&other, "change ui");
    lab.agentree(&["rm", "other"]);
    let said = lab.agentree(&["new", "other", "--fresh"]);
    assert_eq!(built(Path::new(said.out.trim_end())), ["docs"]);
    assert!(said.err.contains("not copied, because it was not built from this branch's files"), "{}", said.err);
    // Nobody misses what he has told us to skip.
    let skip = ["docs", "ui", "web"].map(|name| format!("packages/{name}/dist"));
    write(&lab.main, &[("agentree.toml", &format!("[files]\nskip = {skip:?}\n"))]);
    lab.agentree(&["rm", "other"]);
    let said = lab.agentree(&["new", "other", "--fresh"]);
    assert!(!said.err.contains("not copied"), "{}", said.err);
}

/// Waits until the clock of any file system has moved on.
fn wait() {
    std::thread::sleep(std::time::Duration::from_millis(20));
}

/// Npm does this to its lockfile whenever it installs something. If git converts line ends, as it usually does on Windows,
/// the file is not even what git has.
#[test]
fn build_results_are_copied_if_a_file_was_only_written_again_before() {
    for converts in ["false", "true"] {
        let (lab, file) = (packages(), "package-lock.json");
        lab.git(&["config", "core.autocrlf", converts]);
        write(
            &lab.main,
            &[(file, "{\"packages\": {\n}}\n"), ("node_modules/.package-lock.json", r#"{"packages": {}}"#)],
        );
        lab.commit("lockfile");
        std::fs::remove_file(lab.main.join(file)).unwrap();
        lab.git(&["checkout", "-q", "--", file]);
        let (own, text) = (own_worktree(&lab, "main"), read(lab.main.join(file)));
        assert_eq!(text.contains('\r'), converts == "true");
        wait();
        [&lab.main, &own].iter().for_each(|top| write(top, &[(file, &text)]));
        build(&lab);
        lab.agentree(&["adopt", own.to_str().unwrap()]);
        assert_eq!([built(&lab.checkout("x")), built(&own)], [["docs", "ui", "web"]; 2], "{converts}");
    }
}

/// The sources are the same as before, but not what was built in between.
#[test]
fn build_results_of_an_edit_that_was_undone_are_left_out() {
    let lab = packages();
    let source = "packages/docs/src/index.ts";
    write(&lab.main, &[(source, "2\n")]);
    wait();
    write(&lab.main, &[("packages/docs/dist/index.js", "built from 2\n")]);
    wait();
    write(&lab.main, &[(source, "1\n")]);
    assert_eq!(built(&lab.checkout("x")), ["ui", "web"]);
}

/// Then the source has the time that it had before. On Windows, nothing tells that it was somewhere else.
#[cfg(unix)]
#[test]
fn build_results_of_a_source_that_has_replaced_another_one_are_left_out() {
    let lab = packages();
    let [source, elsewhere] = ["packages/docs/src/index.ts", "original.ts"].map(|path| lab.main.join(path));
    common::rename(&source, &elsewhere);
    write(&lab.main, &[("packages/docs/src/index.ts", "2\n"), ("packages/docs/dist/index.js", "built from 2\n")]);
    wait();
    common::rename(&elsewhere, &source);
    assert_eq!(built(&lab.checkout("x")), ["ui", "web"]);
}

/// A compiler would believe its record, and Make an empty file. But nothing else is built again, and nothing at all because of
/// a report.
#[test]
fn build_results_with_the_address_of_another_server_are_left_out_with_what_says_that_they_are_there() {
    let ignored = "dist\nnode_modules\n.env\n.stamps\nplaywright-report\n*.tsbuildinfo\n";
    // The last one can be about any package.
    let records = ["packages/ui/app.tsbuildinfo", "packages/web/app.tsbuildinfo", "app.tsbuildinfo"];
    for (result, kept) in [("packages/web/dist/index.js", 1), ("playwright-report/index.html", 3)] {
        let lab = packages();
        write(&lab.main, &[(".env", "PORT=3000\nAPI_URL=http://localhost:3000/api\n"), (".gitignore", ignored)]);
        lab.commit("settings");
        wait();
        let built = ["docs", "ui", "web"].map(|name| format!("packages/{name}/dist/index.js"));
        write(&lab.main, &built.each_ref().map(|path| (path.as_str(), "built\n")));
        write(&lab.main, &[(result, "fetch('http://localhost:3000/api')\n"), (".stamps/build", "")]);
        write(&lab.main, &records.map(|path| (path, "{}")));
        let said = lab.agentree(&["new", "x"]);
        let top = Path::new(said.out.trim_end());
        let missing: Vec<&String> = built.iter().filter(|path| !top.join(path).exists()).collect();
        let is_built = built.iter().any(|path| path == result);
        assert_eq!(missing, Vec::from_iter(is_built.then_some(&built[2])), "{}", said.err);
        assert!(!top.join(result).exists());
        assert_eq!(present(top, &records), records[..kept], "without {result}");
        assert_eq!(said.err.contains("not copied, because it may contain localhost:3000"), is_built, "{}", said.err);
        assert_eq!(time(top, ".stamps/build") < time(top, "packages/web/src/index.ts"), is_built);
    }
}

/// A program can put an address together from a port that the settings or a script contain.
#[test]
fn build_results_with_the_address_of_another_server_are_left_out_even_if_only_its_port_is_known() {
    let lab = packages();
    let script = r#"{"name": "web", "scripts": {"dev": "vite --port 5000"}, "dependencies": {"@shop/ui": "*"}}"#;
    write(&lab.main, &[("packages/web/package.json", script), ("turbo.json", "{}"), (".env", "API_PORT=4000\n")]);
    lab.commit("a port");
    build(&lab);
    write(&lab.main, &[("packages/docs/dist/index.js", "listen(4000); fetch('http://localhost:40001')\n")]);
    let has_own_cache = |top: &Path| top.join(".turbo/config.json").exists();
    let top = lab.checkout("x");
    assert_eq!((built(&top), has_own_cache(&top)), (["docs", "ui", "web"].map(str::to_owned).to_vec(), false));
    for (result, address) in [("ui", "127.0.0.1:4000"), ("web", "[::1]:5000")] {
        build(&lab);
        let page = format!("fetch('http://{address}/api')\n");
        write(&lab.main, &[(&format!("packages/{result}/dist/index.js"), &page)]);
        let said = lab.agentree(&["new", result]);
        let top = Path::new(said.out.trim_end());
        assert!(!built(top).contains(&result.to_owned()) && has_own_cache(top), "{}", said.err);
        assert!(said.err.contains(&format!("not copied, because it may contain {address}: ")), "{}", said.err);
    }
}

/// Such as a large model that a program loads from there.
#[test]
fn what_is_shared_inside_of_build_results_is_there_without_them() {
    let (lab, shared) = (packages(), "packages/web/dist/models");
    write(&lab.main, &[("agentree.toml", &format!("[files]\nshare = [\"{shared}\"]\n")), (".env", ADDRESS)]);
    let page = ("packages/web/dist/index.js", "fetch('http://localhost:3000/api')\n");
    write(&lab.main, &[page, (&format!("{shared}/base"), "weights")]);
    let said = lab.agentree(&["new", "x"]);
    let top = Path::new(said.out.trim_end());
    assert_eq!(common::real(&top.join(shared)), lab.main.join(shared));
    assert_eq!(names_in(&top.join("packages/web/dist")), ["models"]);
    let note = "not copied, because it may contain localhost:3000: packages/web/dist\n";
    assert!(said.err.replace('\\', "/").contains(note), "{}", said.err);
}

/// Makes the branch `name`, on which these files are different, and goes back to `main`.
fn branch_with(lab: &Lab, name: &str, files: &[(&str, &str)]) {
    lab.git(&["switch", "-q", "-c", name]);
    write(&lab.main, files);
    lab.commit(name);
    lab.git(&["switch", "-q", "main"]);
}

/// Writes something that begins like what a compiler makes. Without this name, only its mode tells that it is a program.
fn write_compiled(top: &Path, path: &str) {
    write(top, &[(path, "\u{7f}ELF, as far as its beginning tells")]);
    #[cfg(unix)]
    std::fs::set_permissions(top.join(path), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// Which of these paths a checkout has.
fn present<'a>(top: &Path, paths: &[&'a str]) -> Vec<&'a str> {
    paths.iter().filter(|path| top.join(path).exists()).copied().collect()
}

/// Nobody has to declare that one package uses the files of another one if nothing connects them.
#[test]
fn without_workspaces_a_package_may_use_any_file() {
    let package = r#"{"private": true}"#;
    let lab = Lab::new(&[
        (".gitignore", "dist\n"),
        ("server/package.json", package),
        ("server/index.ts", "import '../shared/price'\n"),
        ("shared/package.json", package),
        ("shared/price.ts", "100\n"),
    ]);
    branch_with(&lab, "other", &[("shared/price.ts", "999\n")]);
    wait();
    write(&lab.main, &[("server/dist/index.js", "100\n")]);
    assert_eq!(names_in(&lab.checkout("other").join("server")), ["index.ts", "package.json"]);
    assert!(lab.checkout("same").join("server/dist/index.js").exists());
}

/// Git knows more files than there are in such a checkout. But somebody can also hide from git that he has deleted one.
#[test]
fn files_that_a_sparse_checkout_leaves_out_do_not_count_as_changed() {
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("a/index.js", "1\n"), ("b/index.js", "1\n")]);
    lab.git(&["sparse-checkout", "set", "--cone", "a"]);
    wait();
    write(&lab.main, &[("a/dist/index.js", "1\n")]);
    let paths = ["a/index.js", "a/dist", "b"];
    assert_eq!(present(&lab.checkout("x"), &paths), ["a/index.js", "a/dist"]);
    lab.git(&["update-index", "--skip-worktree", "a/index.js"]);
    std::fs::remove_file(lab.main.join("a/index.js")).unwrap();
    assert_eq!(present(&lab.checkout("y"), &paths), ["a/index.js"]);
}

/// The compiler would believe that the results are there.
#[test]
fn records_of_a_compiler_are_left_out_together_with_its_results() {
    let ignored = "dist\nnode_modules\n.cache\ntmp\n*.tsbuildinfo\n";
    let lab = Lab::new(&[(".gitignore", ignored), ("package.json", "{}"), ("index.ts", "1\n")]);
    branch_with(&lab, "other", &[("index.ts", "2\n")]);
    wait();
    let records = [
        ".tsbuildinfo",
        ".cache/tsbuildinfo.json",
        ".cache/tsc/app.tsbuildinfo",
        "node_modules/.tmp/app.tsbuildinfo",
        "tmp/app.tsbuildinfo",
        "app.tsbuildinfo",
    ];
    write(&lab.main, &records.map(|path| (path, "{}")));
    write(&lab.main, &[("dist/index.js", "1\n"), ("node_modules/a/index.js", "1\n"), (".cache/other", "1\n")]);
    assert_eq!(present(&lab.checkout("same"), &records), records);
    let other = lab.checkout("other");
    assert_eq!(present(&other, &records), [""; 0]);
    assert_eq!(
        present(&other, &["dist", "node_modules/a/index.js", ".cache/other"])[..],
        ["node_modules/a/index.js", ".cache/other"]
    );
}

/// It looks at everything and finds that there is nothing to write, for example after a change inside of another package.
/// Then it writes only its record again, beside the results or among them. But it also does that after a mere check of
/// types.
#[test]
fn an_older_result_is_right_only_if_typescript_has_found_that() {
    let cases = [
        ("app.tsbuildinfo", r#"{"options":{"outDir":"./dist"}}"#, true),
        ("dist/app.tsbuildinfo", r#"{"options":{"outDir":"./esm"}}"#, true),
        ("dist/esm/app.tsbuildinfo", r#"{"options":{"outDir":"./"}}"#, true),
        ("app.tsbuildinfo", r#"{"options":{"outDir":"./dist"},"affectedFilesPendingEmit":[1]}"#, false),
        // This is all that version 7 says if it writes nothing because of an error.
        ("app.tsbuildinfo", r#"{"options":{"outDir":"./dist"},"changeFileSet":[1]}"#, false),
        ("app.tsbuildinfo", r#"{"options":{"emitDeclarationOnly":true,"outDir":"./dist"}}"#, false),
        ("app.tsbuildinfo", r#"{"options":{"outDir":"./types"}}"#, false),
        ("app.tsbuildinfo", "{}", false),
    ];
    let lab = Lab::new(&[(".gitignore", "dist\n*.tsbuildinfo\n")]);
    let package = |at: usize| lab.main.join(at.to_string());
    (0..cases.len()).for_each(|at| write(&package(at), &[("package.json", "{}"), ("dist/index.js", "built\n")]));
    wait();
    (0..cases.len()).for_each(|at| write(&package(at), &[("index.ts", "1\n")]));
    lab.commit("edit");
    wait();
    cases.iter().enumerate().for_each(|(at, (record, text, _))| write(&package(at), &[(record, text)]));
    let top = lab.checkout("x");
    for (at, (record, text, is_right)) in cases.iter().enumerate() {
        let found = present(&top.join(at.to_string()), &["dist", record]);
        assert_eq!(found.len(), if *is_right { 2 } else { 0 }, "{record}: {text}");
    }
}

/// Git gives new times only to files that it writes.
#[test]
fn a_look_at_a_branch_that_has_more_files_does_not_make_results_wrong() {
    let lab = packages();
    branch_with(&lab, "experiment", &[("packages/docs/src/more.ts", "2\n")]);
    assert_eq!(built(&lab.checkout("x")), ["docs", "ui", "web"]);
}

/// Make and Task would take these for signs that nothing has to be done.
#[test]
fn an_empty_file_or_a_record_does_not_keep_make_from_building_what_was_left_out() {
    let ignored = "bin\ndist\n.stamps\n.task\nlocal.json\n";
    let lab = Lab::new(&[(".gitignore", ignored), ("index.js", "1\n"), ("README.md", "1\n")]);
    branch_with(&lab, "other", &[("README.md", "2\n")]);
    wait();
    write(&lab.main, &[("dist/index.js", "1\n"), (".task/checksum/build", "0123\n"), ("local.json", "{}\n")]);
    write(&lab.main, &[(".stamps/build", "")]);
    let (same, other) = (lab.checkout("same"), lab.checkout("other"));
    assert_eq!(
        (present(&same, &["dist", ".task/checksum"]).len(), present(&other, &["dist", ".task/checksum"]).len()),
        (2, 0)
    );
    assert!(time(&same, ".stamps/build") > time(&same, "index.js"));
    assert!(time(&other, ".stamps/build") < time(&other, "index.js"));
    assert_eq!(time(&other, "local.json"), time(&lab.main, "local.json"));
    // This one is left out because of the path in it.
    write(&lab.main, &[("bin/shop.a", &library(lab.main.join("data").to_str().unwrap()))]);
    let bound = lab.checkout("bound");
    assert_eq!(present(&bound, &["bin/shop.a", "dist"]), ["dist"]);
    assert!(time(&bound, ".stamps/build") < time(&bound, "index.js"));
}

/// The index of the main checkout names only the commit of a submodule.
#[test]
fn results_made_with_changes_in_a_submodule_are_left_out() {
    let library = Lab::new(&[(".gitignore", "dist\nbuild\n"), ("price.js", "100\n")]);
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("a.js", "1\n")]);
    std::fs::write(lab.root().join("gitconfig"), "[protocol \"file\"]\n\tallow = always\n").unwrap();
    lab.git(&["submodule", "add", "-q", library.main.to_str().unwrap(), "lib"]);
    lab.commit("submodule");
    wait();
    write(&lab.main, &[("dist/a.js", "100\n"), ("lib/dist/price.js", "100\n"), ("lib/build/CMakeCache.txt", "")]);
    let results = ["dist", "lib/dist"];
    // CMake would compile the sources of the main checkout.
    assert_eq!(present(&lab.checkout("clean"), &[&results[..], &["lib/build"]].concat()), results);
    // A new file, an edit, and another commit.
    write(&lab.main, &[("lib/new.js", "555\n")]);
    let said = lab.agentree(&["new", "added"]);
    assert_eq!(present(Path::new(said.out.trim_end()), &results), [""; 0]);
    assert!(said.err.contains(&Path::new("lib").join("dist").display().to_string()), "{}", said.err);
    lab.git_in(&lab.main.join("lib"), &["clean", "-fdq"]);
    write(&lab.main, &[("lib/price.js", "555\n")]);
    assert_eq!(present(&lab.checkout("edited"), &results), [""; 0]);
    lab.commit_in(&lab.main.join("lib"), "work");
    assert_eq!(present(&lab.checkout("ahead"), &results), [""; 0]);
}

/// Scripts and documents are seldom read by a generator, but often written. Everything else can have a part in what it writes.
#[test]
fn modules_and_generated_code_are_left_out_because_of_their_sources_and_named_because_of_other_files() {
    let lab = Lab::new(&[
        (".gitignore", "src/generated\n*.so\n"),
        ("README.md", "1\n"),
        ("api/swagger.yaml", "price: number\n"),
        ("locales/de.json", "{}\n"),
        ("setup.py", "1\n"),
        ("shop/_fast.c", "1\n"),
        ("shop/main.py", "1\n"),
        ("src/price.c", "100\n"),
        ("src/prices.def", "100\n"),
    ]);
    // Only the first one is beside its source. Somebody may have installed the second one.
    let (fast, price, code) = ("shop/_fast.so", "shop/_price.so", "src/generated/api.ts");
    let cases: [(&str, &[&str], &str); 7] = [
        ("README.md", &[], ""),
        ("shop/main.py", &[], ""),
        ("src/price.c", &[fast], price),
        ("src/prices.def", &[fast], price),
        ("api/swagger.yaml", &[code], ""),
        ("locales/de.json", &[], "src/generated"),
        ("setup.py", &[], "shop/_fast.so and 2 more"),
    ];
    for (at, (path, ..)) in cases.iter().enumerate() {
        branch_with(&lab, &format!("b{at}"), &[(path, "2\n")]);
    }
    wait();
    write(&lab.main, &[(code, "number\n")]);
    [fast, price].iter().for_each(|path| write_compiled(&lab.main, path));
    for (at, (path, left_out, named)) in cases.iter().enumerate() {
        let said = lab.agentree(&["new", &format!("b{at}")]);
        let notes = said.err.replace('\\', "/");
        let there = present(Path::new(said.out.trim_end()), &[fast, price, code]);
        let missing: Vec<&str> = [fast, price, code].into_iter().filter(|path| !there.contains(path)).collect();
        assert_eq!(missing, *left_out, "another {path}: {notes}");
        assert_eq!(notes.contains("not copied"), !missing.is_empty(), "another {path}: {notes}");
        let doubt = notes.split_once("if in doubt, build it again: ").and_then(|(_, names)| names.lines().next());
        assert_eq!(doubt.unwrap_or_default(), *named, "another {path}: {notes}");
    }
}

#[test]
fn a_native_module_that_is_older_than_its_source_is_left_out() {
    let sources = |price| [("price.c", price), ("lib/price.c", price)];
    let lab = Lab::new(&[(".gitignore", "*.node\n*.so\n"), ("package.json", "{}")]);
    write(&lab.main, &sources("100\n"));
    lab.commit("sources");
    lab.git(&["switch", "-q", "-c", "other"]);
    write(&lab.main, &sources("999\n"));
    lab.commit("other");
    // In a package, results can also be in a directory of this name. But here, git tracks it.
    let modules = ["price.so", "lib/price.node"];
    modules.iter().for_each(|path| write_compiled(&lab.main, path));
    lab.git(&["switch", "-q", "main"]);
    assert_eq!(present(&lab.checkout("x"), &modules), [""; 0]);
}

/// Where git tracks a source of the same name, nobody has installed a library. Python finds what was compiled before the
/// script that it was made from.
#[test]
fn a_library_beside_its_source_is_left_out_if_the_branch_has_another_one() {
    let lab = Lab::new(&[(".gitignore", "*.dylib\n*.so\n"), ("native/price.c", "100\n"), ("shop/tax.py", "20\n")]);
    branch_with(&lab, "compiled", &[("native/price.c", "999\n")]);
    branch_with(&lab, "script", &[("shop/tax.py", "99\n")]);
    wait();
    let libraries = ["native/libprice.dylib", "shop/tax.cpython-315-darwin.so"];
    libraries.iter().for_each(|path| write_compiled(&lab.main, path));
    for (branch, expected) in [("same", &libraries[..]), ("compiled", &libraries[1..]), ("script", &libraries[..1])] {
        assert_eq!(present(&lab.checkout(branch), &libraries), expected, "{branch}");
    }
}

/// Make does not compile a module again because of the source of another one, and generators do not write what stays the
/// same. So no build would bring them back.
#[test]
fn a_time_alone_does_not_make_modules_and_generated_code_wrong() {
    let lab = Lab::new(&[
        (".gitignore", "*.so\ngenerated\n"),
        ("one.c", "1\n"),
        ("two.c", "1\n"),
        ("web/package.json", "{}"),
        ("web/schema.graphql", "type Price\n"),
    ]);
    wait();
    let made = ["one.so", "two.so", "web/generated/schema.ts"];
    write_compiled(&lab.main, made[0]);
    write(&lab.main, &[(made[2], "Price\n")]);
    wait();
    write(&lab.main, &[("two.c", "2\n"), ("web/schema.graphql", "# In dollars\ntype Price\n")]);
    lab.commit("others");
    wait();
    write_compiled(&lab.main, made[1]);
    let said = lab.agentree(&["new", "x"]);
    assert_eq!(present(Path::new(said.out.trim_end()), &made), made, "{}", said.err);
    assert!(!said.err.contains("built"), "{}", said.err);
}

/// Somebody may have edited them before, and undone that after. The lockfile has a part in all that is generated.
#[test]
fn modules_and_generated_code_are_left_out_if_their_sources_were_written_again_after_them() {
    let sources = [("package-lock.json", "{}\n"), ("price.c", "1\n"), ("schema.graphql", "type Price\n")];
    let lab = Lab::new(&[&[(".gitignore", "*.so\ngenerated\n")], &sources[..]].concat());
    let made = ["price.so", "generated/schema.ts"];
    wait();
    write(&lab.main, &sources);
    wait();
    write_compiled(&lab.main, made[0]);
    write(&lab.main, &[(made[1], "Price\n")]);
    let said = lab.agentree(&["new", "before"]);
    assert_eq!(present(Path::new(said.out.trim_end()), &made), made, "{}", said.err);
    assert!(!said.err.contains("built"), "{}", said.err);
    wait();
    write(&lab.main, &sources);
    assert_eq!(present(&lab.checkout("after"), &made), [""; 0]);
}

/// Nobody could make such data again.
#[test]
fn data_among_generated_files_is_there_whatever_a_branch_has_changed() {
    let lab = Lab::new(&[(".gitignore", "generated\n"), ("app.yaml", "1\n"), ("data/README.md", "1\n")]);
    branch_with(&lab, "settings", &[("app.yaml", "2\n")]);
    lab.git(&["switch", "-q", "-c", "cleanup"]);
    lab.git(&["rm", "-q", "-r", "data"]);
    lab.commit("cleanup");
    lab.git(&["switch", "-q", "main"]);
    let made = ["data/generated/labels.csv", "data/generated/make.py"];
    write(&lab.main, &made.map(|path| (path, "")));
    for branch in ["settings", "cleanup"] {
        let said = lab.agentree(&["new", branch]);
        assert_eq!(present(Path::new(said.out.trim_end()), &made), made, "{branch}: {}", said.err);
    }
}

#[test]
fn a_new_file_in_an_adopted_worktree_is_missing_in_the_results_of_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("src/index.js", "1\n")]);
    write(&lab.main, &[("dist/index.js", "1\n")]);
    for (name, expected) in [("with-new-file", false), ("without", true)] {
        let top = lab.root().join(name);
        lab.git(&["worktree", "add", "-q", top.to_str().unwrap()]);
        if !expected {
            write(&top, &[("src/prices.js", "2\n")]);
        }
        lab.agentree(&["adopt", top.to_str().unwrap()]);
        assert_eq!(top.join("dist").exists(), expected, "{name}");
    }
}

/// A program for the web reads the schema of the server, but does not say so in its `package.json`.
#[test]
fn generated_code_depends_on_schemas_of_all_packages() {
    let lab = Lab::new(&[
        (".gitignore", "generated\n"),
        ("package.json", r#"{"workspaces": ["*"]}"#),
        ("server/package.json", "{}"),
        ("server/schema.graphql", "type Price\n"),
        ("web/package.json", "{}"),
    ]);
    branch_with(&lab, "other", &[("server/schema.graphql", "type Cost\n")]);
    wait();
    write(&lab.main, &[("web/generated/schema.ts", "Price\n")]);
    assert_eq!(present(&lab.checkout("same"), &["web/generated"]), ["web/generated"]);
    assert_eq!(present(&lab.checkout("other"), &["web/generated"]), [""; 0]);
}

/// Nobody can tell whether they were built here. Without them, more fails than with old ones.
#[test]
fn programs_and_libraries_in_places_for_installed_ones_are_there_whatever_a_branch_has_changed() {
    let lab = Lab::new(&[
        (".gitignore", ".bundle\nCarthage\nbin\nenv\n*.node\n*.so\n*.wasm\n"),
        ("price.c", "100\n"),
        ("lib/duckdb.h", "\n"),
        ("web/package.json", "{}"),
    ]);
    branch_with(&lab, "other", &[("price.c", "999\n")]);
    wait();
    let installed = [
        ".bundle/ruby/3.5.0/gems/json/parser.bundle",
        "Carthage/Build/Alamofire.framework/Alamofire",
        "bin/tailwindcss",
        "env/conda-meta/history",
        "env/lib/python3.15/site-packages/numpy/_core.so",
        // These are in directories with files that git tracks.
        "lib/duckdb.wasm",
        "lib/libduckdb.so",
        "web/keytar.node",
    ];
    installed.iter().for_each(|path| write_compiled(&lab.main, path));
    let said = lab.agentree(&["new", "other"]);
    assert_eq!(present(Path::new(said.out.trim_end()), &installed), installed);
    assert!(!said.err.contains("not copied"), "{}", said.err);
    // They may still have been built from the file that is another one here.
    let doubt = "if in doubt, build it again: lib/libduckdb.so and web/keytar.node";
    assert!(said.err.replace('\\', "/").contains(doubt), "{}", said.err);
    let said = lab.agentree(&["new", "same"]);
    assert!(!said.err.contains("in doubt"), "{}", said.err);
}

/// Whoever starts it there does not ask Cargo whether it is right. Cargo puts it back without compiling.
#[test]
fn programs_of_another_branch_are_not_in_the_build_directory_of_cargo() {
    let lab = workspace();
    let program = format!("target/debug/app{}", std::env::consts::EXE_SUFFIX);
    // Cargo does not know what build scripts have put there.
    let others = ["target/debug/sidecar", "target/debug/words.txt"];
    write(&lab.main, &others.map(|path| (path, "")));
    let top = lab.checkout("x");
    assert!(lab.main.join(&program).exists() && !top.join(&program).exists());
    assert_eq!(present(&top, &others), others);
    assert_eq!(run(&lab, &top).0, right("main", &top));
    assert!(top.join(&program).exists());
    lab.agentree(&["rm", "x"]);
    lab.settle();
    let released = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
    assert!(!released.join(&program).exists());
    assert_eq!(present(&released, &others), others);
}

/// Modification time of a file.
fn time(top: &Path, path: &str) -> SystemTime {
    std::fs::metadata(top.join(path)).unwrap().modified().unwrap()
}

fn set_time(file: &Path, time: SystemTime) {
    std::fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
}

/// Gives a file a time that is a year ago.
fn make_older(file: &Path) {
    set_time(file, SystemTime::now() - Duration::from_hours(24 * 365));
}

/// Make looks only at times.
#[test]
fn objects_of_the_main_checkout_do_not_look_newer_than_other_sources() {
    let lab = Lab::new(&[(".gitignore", "*.o\nobjects\n.stamps\n"), ("price.c", "100\n")]);
    for branch in ["a", "b"] {
        lab.git(&["branch", branch]);
    }
    write(&lab.main, &[("price.c", "999\n")]);
    lab.commit("another price");
    wait();
    write(&lab.main, &[("price.o", "999\n"), ("objects/price.o", "999\n"), (".stamps/build", "")]);
    let is_outdated = |top: &Path, object: &str| time(top, object) < time(top, "price.c");
    let all = ["price.o", "objects/price.o", ".stamps/build"];
    let top = lab.checkout("a");
    assert!(all.iter().all(|object| is_outdated(&top, object)));

    // What the checkout has built itself stays. Both branches have the same source.
    write(&top, &[("price.o", "100\n")]);
    set_time(&top.join("price.o"), time(&top, "price.c") + Duration::from_secs(1));
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let top = lab.checkout("b");
    assert_eq!(lab.slots().len(), 1);
    assert_eq!((read(top.join("price.o")).as_str(), is_outdated(&top, "price.o")), ("100\n", false));
    assert!(all[1..].iter().all(|object| is_outdated(&top, object)));
}

/// Make would compile everything again, or not enough.
#[test]
fn objects_have_the_same_age_as_in_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "objects\n"), ("price.c", "100\n"), ("same.c", "1\n")]);
    lab.git(&["branch", "a"]);
    let objects = [("objects/price.o", "100\n"), ("objects/same.o", "1\n")];
    write(&lab.main, &objects);
    for path in ["same.c", "objects/price.o", "objects/same.o"] {
        make_older(&lab.main.join(path));
    }
    write(&lab.main, &[("price.c", "999\n")]);
    lab.commit("another price");
    let is_outdated = |top: &Path, name: &str| {
        let [object, source] = [format!("objects/{name}.o"), format!("{name}.c")];
        time(top, &object) < time(top, &source)
    };
    for branch in ["a", "b"] {
        let top = lab.checkout(branch);
        assert!(is_outdated(&top, "price") && !is_outdated(&top, "same"), "{branch}");
        // Its own objects are newer. Those of the main checkout have the same contents.
        write(&top, &objects);
        lab.agentree(&["rm", branch]);
        lab.settle();
    }
    assert_eq!(lab.slots().len(), 1);
}

/// Cargo runs a build script again if a directory that this one reads has changed.
#[test]
fn a_directory_looks_new_if_only_the_main_checkout_has_some_of_its_files() {
    let lab = Lab::new(&[(".gitignore", "target\n"), ("data/a.txt", ""), ("same/a.txt", "")]);
    write(&lab.main, &[("data/new/b.txt", "")]);
    wait();
    write(&lab.main, &[("target/.rustc_info.json", "{}")]);
    let (top, built) = (lab.checkout("x"), time(&lab.main, "target/.rustc_info.json"));
    assert!(time(&top, "same") < built);
    assert!(time(&top, "data") > built);
}

/// Make also generates sources from others.
#[test]
fn a_generated_source_of_the_main_checkout_looks_older_than_what_git_has_written() {
    let lab = Lab::new(&[(".gitignore", "parser.c\n*.o\n"), ("parser.y", "1\n")]);
    for branch in ["111", "222"] {
        branch_with(&lab, branch, &[("parser.y", branch)]);
    }
    write(&lab.main, &[("parser.c", "1\n")]);
    let top = lab.checkout("111");
    write(&top, &[("parser.c", "111\n"), ("parser.o", "111\n")]);
    lab.agentree(&["rm", "111"]);
    lab.settle();
    let top = lab.checkout("222");
    assert_eq!((lab.slots().len(), read(top.join("parser.c")).as_str()), (1, "1\n"));
    assert!(time(&top, "parser.o") < time(&top, "parser.c") && time(&top, "parser.c") < time(&top, "parser.y"));
}

/// A worktree for the branch `branch` that somebody has made for himself.
fn own_worktree(lab: &Lab, branch: &str) -> PathBuf {
    let top = lab.root().join("own");
    lab.git(&["worktree", "add", "-q", "--detach", top.to_str().unwrap(), branch]);
    top
}
/// The main checkout was built after somebody has made the worktree.
#[test]
fn results_of_the_main_checkout_do_not_look_newer_than_the_sources_of_an_adopted_worktree() {
    let lab = Lab::new(&[
        (".gitignore", "*.o\n.stamps\nbin\nnode_modules\nobj\nparser.c\nshop.css\n"),
        ("app.json", r#"{"compilerOptions": {"noEmit": true}}"#),
        ("price.c", "100\n"),
    ]);
    branch_with(&lab, "other", &[("price.c", "200\n")]);
    let top = own_worktree(&lab, "other");
    wait();
    // Make also generates sources from others, in any language.
    let generated = ["obj/parser.c", "parser.c", "shop.css"];
    let built = [&[".stamps/build", "bin/shop", "node_modules/.tmp/app.tsbuildinfo"][..], &generated].concat();
    write(&lab.main, &generated.map(|path| (path, "100\n")));
    write(&lab.main, &[("price.o", "100\n"), (built[0], ""), (built[2], "{}")]);
    write_compiled(&lab.main, built[1]);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(present(&top, &built), built);
    assert!(built.iter().all(|path| time(&top, path) < time(&top, "price.c")));
    // Make would only build it again.
    assert!(!top.join("price.o").exists());
}

/// Somebody may have built something from them elsewhere, or have the same file in another place as well.
#[test]
fn nothing_in_an_adopted_worktree_gets_another_time() {
    let lab = Lab::new(&[(".gitignore", "*.o\nlog\nlocal.ini\n"), ("price.c", "100\n"), ("same.c", "1\n")]);
    write(&lab.main, &[("same.o", "1\n"), ("log/development.log", "")]);
    let top = own_worktree(&lab, "main");
    write(&top, &[("price.c", "200\n"), ("new.c", "1\n"), ("local.ini", "1\n")]);
    let files = ["price.c", "same.c", "new.c", "local.ini"];
    files.iter().for_each(|path| make_older(&top.join(path)));
    let times = files.map(|path| time(&top, path));
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(files.map(|path| time(&top, path)), times);
}

/// What was built there did not have it.
#[test]
fn a_source_that_comes_to_an_adopted_worktree_after_a_build_looks_new() {
    let lab = Lab::new(&[(".gitignore", "*.o\nlocal.c\n"), ("price.c", "100\n")]);
    write(&lab.main, &[("local.c", "1\n")]);
    make_older(&lab.main.join("local.c"));
    let top = own_worktree(&lab, "main");
    write(&top, &[("price.o", "")]);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert!(time(&top, "local.c") >= time(&top, "price.o"));
}

/// Cargo looks for files that are newer than what it has built.
#[test]
fn an_adopted_worktree_is_built_from_its_own_files_and_needs_no_other_packages() {
    // Without a path in it. Whatever has one is built again anyway.
    let main = |word: &str| format!("fn main() {{ print!(\"{word}\"); }}\n");
    let lab = with_macros(&[("app/src/main.rs", &main("main"))]);
    branch_with(&lab, "other", &[("app/src/main.rs", &main("side"))]);
    let top = own_worktree(&lab, "other");
    make_older(&top.join("app/src/main.rs"));
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(run(&lab, &top), ("side".into(), vec!["app".into()]));
}

/// Python and mypy take a file for unchanged if it has the same size and was written in the same second as before.
#[test]
fn every_version_of_a_python_file_has_a_second_of_its_own() {
    let lab = Lab::new(&[("price.py", "100\n")]);
    for branch in ["111", "222"] {
        branch_with(&lab, branch, &[("price.py", branch)]);
    }
    make_older(&lab.main.join("price.py"));
    lab.git(&["status"]);
    let top = lab.checkout("111");
    // Somebody who edits it in the next second must not run the old code.
    assert!(time(&top, "price.py") <= SystemTime::now());
    lab.agentree(&["rm", "111"]);
    lab.settle();
    // As if the next branch came in the same second, however long that takes.
    let released = PathBuf::from(lab.slots()[0]["path"].as_str().unwrap());
    let last = SystemTime::now() + Duration::from_mins(1);
    set_time(&released.join("price.py"), last);
    lab.git_in(&released, &["status"]);
    let next = time(&lab.checkout("222"), "price.py");
    assert_eq!(lab.slots().len(), 1);
    let [last, next] = [last, next].map(|time| time.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs());
    assert!(last < next, "{last} {next}");
}

/// Somebody may have run it there, and git does not know the edit.
#[test]
fn a_python_file_does_not_have_the_second_of_an_edit_in_the_main_checkout() {
    let lab = Lab::new(&[(".gitignore", "__pycache__\n"), ("price.py", "100\n")]);
    write(&lab.main, &[("price.py", "999\n"), ("__pycache__/price.cpython-315.pyc", "")]);
    // As if the checkout was made in the same second, however long that takes.
    let edited = SystemTime::now() + Duration::from_mins(1);
    set_time(&lab.main.join("price.py"), edited);
    let top = lab.checkout("x");
    assert_eq!(read(top.join("price.py")), "100\n");
    assert!(time(&top, "price.py") > edited);
}

/// Cargo would look for a package in the empty directory.
#[test]
fn a_used_checkout_has_no_directory_of_a_package_that_is_gone() {
    let lab = Lab::new(&[(".gitignore", "*.local\n"), ("crates/old/a.rs", "1\n"), ("crates/new/a.rs", "1\n")]);
    write(&lab.main, &[("crates/old/settings.local", "")]);
    lab.checkout("first");
    lab.agentree(&["rm", "first"]);
    lab.settle();
    lab.git(&["rm", "-q", "-r", "crates/old"]);
    std::fs::remove_dir_all(lab.main.join("crates/old")).unwrap();
    lab.commit("cleanup");
    let top = lab.checkout("second");
    assert_eq!((lab.slots().len(), names_in(&top.join("crates"))), (1, vec!["new".to_owned()]));
}

/// Cargo fails if a directory of the workspace has no manifest, and Python imports a package that is not there. But nobody
/// can make settings and data again.
#[test]
fn a_directory_that_a_branch_has_deleted_is_only_there_for_settings_and_data() {
    let lab = Lab::new(&[
        (".gitignore", "__pycache__\nnode_modules\n.env\n*.csv\n*.local.json\n*.so\n"),
        ("crates/old/a.py", "1\n"),
        ("crates/old/_speed.c", "1\n"),
        ("crates/new/a.py", "1\n"),
        ("api/a.py", "1\n"),
        (".claude/settings.json", "{}\n"),
        ("data/README.md", "1\n"),
    ]);
    lab.git(&["switch", "-q", "-c", "cleanup"]);
    lab.git(&["rm", "-q", "-r", "crates/old", "api", ".claude", "data"]);
    lab.commit("cleanup");
    lab.git(&["branch", "again"]);
    lab.git(&["switch", "-q", "main"]);
    let made = [
        "crates/old/__pycache__/a.pyc",
        "crates/old/node_modules/a/index.js",
        "crates/old/_speed.so",
        "api/__pycache__/a.pyc",
    ];
    let of_user = ["api/.env", ".claude/settings.local.json", "data/users.csv"];
    write(&lab.main, &[&made[..], &of_user].concat().iter().map(|path| (*path, "")).collect::<Vec<_>>());
    std::fs::create_dir(lab.main.join("crates/old/empty")).unwrap();
    let verify = |top: &Path| {
        assert_eq!(names_in(&top.join("crates")), ["new"]);
        assert_eq!((present(top, &made), present(top, &of_user)), (vec![], of_user.to_vec()));
    };
    let said = lab.agentree(&["new", "cleanup"]);
    verify(Path::new(said.out.trim_end()));
    assert!(!said.err.contains("not copied"), "{}", said.err);
    let own = own_worktree(&lab, "cleanup");
    lab.agentree(&["adopt", own.to_str().unwrap()]);
    verify(&own);

    lab.agentree(&["rm", "cleanup"]);
    lab.settle();
    let top = lab.checkout("used");
    assert_eq!(present(&top, &made), made);
    lab.agentree(&["rm", "used"]);
    lab.settle();
    let top = lab.checkout("again");
    assert_eq!(lab.slots().len(), 2);
    verify(&top);
}

/// Nobody can tell which requirements the packages fit, and which shell the settings. direnv makes both again.
#[test]
fn what_direnv_has_made_for_one_branch_is_not_used_for_another() {
    let lab = Lab::new(&[(".gitignore", ".direnv\n"), (".envrc", "layout python3\n")]);
    // It activates another environment. That of direnv is left from earlier.
    branch_with(&lab, "second", &[(".envrc", "# layout python3\nsource .venv/bin/activate\n")]);
    let made = [".direnv/CACHEDIR.TAG", ".direnv/python-3.15/pyvenv.cfg", ".direnv/flake-profile-1.rc"];
    let made = made.map(|path| (path, ""));
    write(&lab.main, &made);
    let said = lab.agentree(&["new", "first"]);
    let top = PathBuf::from(said.out.trim_end());
    assert!(!top.join(".direnv").exists());
    assert!(said.err.contains("direnv makes an empty Python environment here"), "{}", said.err);
    write(&top, &made);
    lab.agentree(&["rm", "first"]);
    lab.settle();
    assert_eq!(names_in(&lab.main.join(".git/agentree/kept")), [""; 0]);
    let said = lab.agentree(&["new", "second"]);
    assert!(!Path::new(said.out.trim_end()).join(".direnv").exists());
    assert!(!said.err.contains("Python environment"), "{}", said.err);
    assert_eq!(lab.slots().len(), 1);
}

/// Otherwise git would say that somebody has deleted the submodule.
#[test]
fn a_submodule_keeps_its_directory_where_the_main_checkout_has_files_of_its_own() {
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("lib/price.js", "100\n")]);
    lab.git(&["switch", "-q", "-c", "other"]);
    lab.git(&["rm", "-q", "-r", "lib"]);
    std::fs::create_dir(lab.main.join("lib")).unwrap();
    // Git only gets its files if somebody asks for them.
    write(&lab.main, &[(".gitmodules", "[submodule \"lib\"]\n\tpath = lib\n\turl = ../lib\n\tupdate = none\n")]);
    let commit = lab.git(&["rev-parse", "HEAD"]);
    lab.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},lib", commit.trim())]);
    lab.commit("submodule");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("lib/dist/price.js", "100\n")]);
    let top = lab.checkout("other");
    assert_eq!((names_in(&top.join("lib")), lab.git_in(&top, &["status", "--porcelain"])), (vec![], String::new()));
}

/// Maven never removes what it has copied there once.
#[test]
fn what_maven_has_copied_from_another_branch_is_left_out() {
    let resource = "src/main/resources/1.sql";
    let lab = Lab::new(&[(".gitignore", "target\n"), ("pom.xml", "<project/>\n"), (resource, "1\n")]);
    lab.git(&["branch", "fewer"]);
    write(&lab.main, &[("src/main/resources/2.sql", "2\n")]);
    lab.commit("more");
    wait();
    let copies = ["target/classes/1.sql", "target/classes/2.sql"];
    write(&lab.main, &copies.map(|path| (path, "")));
    assert_eq!(present(&lab.checkout("same"), &copies), copies);
    assert_eq!(present(&lab.checkout("fewer"), &copies), [""; 0]);
}

/// The package is compiled when it is imported, in a directory that works only where it was made. On Windows, that is so
/// for the whole environment.
#[cfg(unix)]
#[test]
fn a_package_compiled_by_meson_has_to_be_installed_again() {
    let lab = Lab::new(&[(".gitignore", ".venv\nbuild\n"), ("meson.build", "")]);
    let loader = ".venv/lib/python3.15/site-packages/_shop_editable_loader.py";
    let compiled = "build/cp315/meson-info/intro.json";
    let text = format!("install({{'shop'}}, {:?}, ['ninja'], False)\n", lab.main.join("build/cp315"));
    write(&lab.main, &[(".venv/pyvenv.cfg", ""), (loader, &text), (compiled, "{}")]);
    let is_told = |branch: &str| {
        let said = lab.agentree(&["new", branch]);
        assert!(!Path::new(said.out.trim_end()).join(compiled).exists());
        said.err.contains("pip install --no-build-isolation -e .")
    };
    assert!(is_told("first"));
    // The environment of a used checkout is kept, but its place is another one.
    write(&lab.root().join("shop-1"), &[(compiled, "{}")]);
    lab.agentree(&["rm", "first"]);
    lab.settle();
    assert!(is_told("second"));
}

/// A repository whose branch `release` has committed what it was built to, as those from which a site is published do.
/// The main checkout ignores that place and has results of its own there.
fn release() -> Lab {
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("package.json", "{}"), ("index.ts", "1\n")]);
    lab.git(&["switch", "-q", "-c", "release"]);
    write(&lab.main, &[("dist/index.js", "release\n")]);
    lab.git(&["add", "-f", "dist"]);
    lab.commit("release");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("dist/index.js", "main\n"), ("dist/chunks/more.js", "main\n")]);
    lab
}

/// Checks that the branch `release` has its own results and no others.
fn verify_release(lab: &Lab, top: &Path) {
    assert_eq!(lab.git_in(top, &["status", "--porcelain", "--ignored"]), "");
    assert_eq!(read(top.join("dist/index.js")), "release\n");
}

#[test]
fn a_branch_that_tracks_build_results_has_them() {
    let lab = release();
    let first = lab.checkout("release");
    verify_release(&lab, &first);
    // The same with a checkout that has had results of another branch.
    lab.agentree(&["rm", "release"]);
    lab.settle();
    let other = lab.checkout("other");
    assert_eq!(read(other.join("dist/index.js")), "main\n");
    lab.agentree(&["rm", "other"]);
    lab.settle();
    let second = lab.checkout("release");
    assert_eq!(lab.slots().len(), 1, "the checkout was not used again");
    verify_release(&lab, &second);
}

#[test]
fn an_adopted_worktree_keeps_its_own_build_results() {
    let lab = release();
    let top = lab.root().join("by-hand");
    lab.git(&["worktree", "add", "-q", top.to_str().unwrap(), "release"]);
    write(&top, &[("dist/index.js", "hours of work\n"), ("dist/own.js", "built here\n")]);
    lab.agentree(&["adopt", top.to_str().unwrap()]);
    assert_eq!(names_in(&top.join("dist")), ["index.js", "own.js"]);
    assert_eq!(read(top.join("dist/index.js")), "hours of work\n");
}

#[test]
fn tracked_files_stay_where_the_main_checkout_ignores_a_directory() {
    let lab = Lab::new(&[(".gitignore", "data/\n"), ("a.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "fixtures"]);
    write(&lab.main, &[("data/tables/users.csv", "id\n"), ("data/files/a", "tracked\n")]);
    lab.git(&["add", "-f", "data"]);
    lab.commit("fixtures");
    lab.git(&["switch", "-q", "main"]);
    // Where the branch has the directory `files`, the main checkout has a file.
    write(&lab.main, &[("data/scratch/own.txt", "1\n"), ("data/files", "ignored\n")]);
    for is_used in [false, true] {
        let top = lab.checkout("fixtures");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "in a used checkout: {is_used}");
        assert_eq!(names_in(&top.join("data")), ["files", "scratch", "tables"], "in a used checkout: {is_used}");
        lab.agentree(&["rm", "fixtures"]);
        lab.settle();
        lab.checkout("other");
        lab.agentree(&["rm", "other"]);
        lab.settle();
    }
}

#[test]
fn a_tracked_directory_is_not_replaced_by_an_ignored_file() {
    let lab = Lab::new(&[(".gitignore", "conf\n"), ("a.txt", "1\n")]);
    lab.git(&["switch", "-q", "-c", "with-directory"]);
    write(&lab.main, &[("conf/a.yml", "a: 1\n")]);
    lab.git(&["add", "-f", "conf"]);
    lab.commit("directory");
    lab.git(&["switch", "-q", "main"]);
    write(&lab.main, &[("conf", "ignored\n")]);
    for is_used in [false, true] {
        let top = lab.checkout("with-directory");
        assert_eq!(lab.git_in(&top, &["status", "--porcelain"]), "", "in a used checkout: {is_used}");
        lab.agentree(&["rm", "with-directory"]);
        lab.settle();
        assert_eq!(read(lab.checkout("other").join("conf")), "ignored\n");
        lab.agentree(&["rm", "other"]);
        lab.settle();
    }
}

#[test]
fn turborepo_gets_a_cache_of_its_own_if_it_does_not_know_the_settings() {
    let lab = packages();
    // Variables are those of the shell, and the pattern is from the template of Turborepo.
    let settings = r#"{
        // "globalDependencies": [".env"],
        "globalDependencies": ["**/.env.*local"],
        "tasks": {"build": {"env": ["VITE_*"]}}
    }"#;
    write(&lab.main, &[("turbo.jsonc", settings)]);
    lab.commit("turbo");
    let shared = lab.checkout("without-settings");
    write(&lab.main, &[(".env", ADDRESS)]);
    let said = lab.agentree(&["new", "with-settings"]);
    let own = Path::new(said.out.trim_end());
    assert!(!shared.join(".turbo/config.json").exists());
    assert!(said.err.contains("globalDependencies in turbo.jsonc do not name .env\n"), "{}", said.err);
    assert_eq!(read(own.join(".turbo/config.json")).replace([' ', '\n'], ""), r#"{"cacheDir":".turbo/cache"}"#);
    lab.verify();
}

/// A name stands for a file at the top, and a pattern can stand for others than it seems.
#[test]
fn turborepo_shares_its_cache_only_if_it_knows_exactly_the_files_with_settings() {
    for (known, is_shared) in [(".env", false), ("**/.env", false), ("packages/web/.env", true)] {
        let lab = packages();
        write(&lab.main, &[("turbo.json", &format!("{{\"globalDependencies\": [\"{known}\"]}}"))]);
        lab.commit("turbo");
        // The second file is the same in all checkouts.
        write(&lab.main, &[("packages/web/.env", ADDRESS), ("packages/ui/.env", "COLOR=red\n")]);
        assert_eq!(!lab.checkout("x").join(".turbo").exists(), is_shared, "{known}");
    }
}

/// Even if its settings name such a file, Nx does not look at what git ignores.
#[test]
fn nx_gets_a_cache_of_its_own_if_the_settings_differ() {
    let lab = packages();
    let settings = r#"{"targetDefaults": {"build": {"inputs": ["{workspaceRoot}/.env"]}}}"#;
    write(&lab.main, &[("nx.json", settings), (".gitignore", "dist\nnode_modules\n.env\n.nx\n")]);
    lab.commit("nx");
    write(&lab.main, &[(".env", ADDRESS), (".nx/cache/1/out", "x")]);
    let said = lab.agentree(&["new", "x"]);
    assert!(
        said.err.contains("Nx may use a cache that all checkouts share, although .env is another one here"),
        "{}",
        said.err
    );
    let top = PathBuf::from(said.out.trim_end());
    let variables = lab.agentree_in(&top, &["env"]).out;
    let cache = top.join(".nx").join("cache");
    assert!(variables.contains(&format!("NX_CACHE_DIRECTORY='{}'", cache.display())), "{variables}");
    assert!(!top.join(".nx/cache/1").exists());
}

/// Whoever reads such a file in a checkout would ask or stop the program of the main checkout.
#[test]
fn a_file_that_names_a_process_of_the_main_checkout_is_not_copied() {
    let lab = Lab::new(&[(".gitignore", ".tool\n"), ("a.txt", "1\n")]);
    let words = common::line("exec sleep 60", "ping -n 60 127.0.0.1");
    let mut command = lab.command(words[0], &lab.main);
    let mut server = command.args(&words[1..]).stdout(std::process::Stdio::null()).spawn().unwrap();
    // Until the child runs its own program, its directory may be ours.
    std::thread::sleep(std::time::Duration::from_millis(200));
    let (running, other) = (server.id(), std::process::id());
    write(
        &lab.main,
        &[
            (".tool/number", &format!("{running}\n")),
            (".tool/state.json", &format!("{{\"dev\": {{\"port\": 3000, \"masterProcessId\": {running}}}}}")),
            (".tool/of-another-project.json", &format!("{{\"pid\": {other}}}")),
            (".tool/settings.json", &format!("{{\"width\": {running}}}")),
        ],
    );
    let top = lab.checkout("x");
    server.kill().unwrap();
    server.wait().unwrap();
    assert_eq!(names_in(&top.join(".tool")), ["of-another-project.json", "settings.json"]);
}

/// Such as the place of test data, or of a library. Somebody may have come to the sources through a link.
#[test]
fn programs_with_the_path_of_the_main_checkout_in_them_are_left_out() {
    let lab = Lab::new(&[(".gitignore", "bin\n")]);
    link(lab.root(), &lab.root().join("code"));
    std::fs::create_dir(lab.root().join("shop-api")).unwrap();
    for place in ["shop", "code/shop", "shop-api", "elsewhere/shop"] {
        let program = library(lab.root().join(place).join("data").to_str().unwrap());
        write(&lab.main, &[(&format!("bin/{}.a", place.replace('/', "-")), &program)]);
    }
    let said = lab.agentree(&["new", "x"]);
    assert_eq!(names_in(&Path::new(said.out.trim_end()).join("bin")), ["elsewhere-shop.a", "shop-api.a"]);
    let note = said.err.lines().find(|line| line.contains("the path of the main checkout is compiled in")).unwrap();
    assert!(["shop.a", "code-shop.a"].iter().all(|name| note.contains(name)), "{note}");
}

/// Many compilers write the path by which somebody has come to the sources.
#[cfg(unix)]
#[test]
fn programs_with_another_name_of_the_main_checkout_in_them_are_left_out() {
    let lab = Lab::new(&[(".gitignore", "bin\n")]);
    let app = lab.root().join("app");
    common::link(&lab.main, &app);
    write(&lab.main, &[("bin/shop.a", &library(app.join("data").to_str().unwrap()))]);
    let said = say(lab.command(env!("CARGO_BIN_EXE_agentree"), &app).args(["new", "x"]).env("PWD", &app));
    assert!(said.err.contains("is compiled in; build it here: bin/shop.a"), "{}", said.err);
}

/// One is in another checkout, and one is not on the list of what a checkout may have.
#[test]
fn programs_that_nobody_expects_in_a_checkout_are_not_mentioned() {
    let lab = Lab::new(&[(".gitignore", "bin\ntrees\n"), (".worktreeinclude", "trees\n")]);
    lab.git(&["worktree", "add", "-q", "trees/other"]);
    let program = library(lab.main.join("data").to_str().unwrap());
    write(&lab.main, &[("bin/shop.a", &program), ("trees/other/bin/shop.a", &program)]);
    let said = lab.agentree(&["new", "x"]);
    assert!(!said.err.contains("compiled in"), "{}", said.err);
}

/// Tools write the path of the sources into the environment, so a mere copy would run the main checkout's code.
#[cfg(unix)]
#[test]
fn a_python_environment_uses_the_sources_of_its_checkout() {
    if common::is_missing("python3") {
        return;
    }
    let lab = Lab::new(&[(".gitignore", ".venv\n__pycache__\n"), ("src/shop.py", "")]);
    let make = lab.command("python3", &lab.main).args(["-m", "venv", "--without-pip", ".venv"]).status();
    assert!(make.unwrap().success());
    let ask = |top: &Path, code: &str| {
        let said = common::say(lab.command(top.join(".venv/bin/python"), top).args(["-c", code]));
        assert_eq!(said.code, 0, "{}", said.err);
        common::real(Path::new(said.out.trim_end()))
    };
    // What an editable installation leaves.
    let packages = ask(&lab.main, "import sysconfig; print(sysconfig.get_path('purelib'))");
    let sources = lab.main.join("src");
    write(&packages, &[("_shop.pth", &format!("{}\n", sources.display()))]);
    assert_eq!(ask(&lab.main, "import shop; print(shop.__file__)"), sources.join("shop.py"));

    let top = lab.checkout("x");
    assert_eq!(ask(&top, "import shop; print(shop.__file__)"), top.join("src/shop.py"));
    assert_eq!(ask(&top, "import sys; print(sys.prefix)"), top.join(".venv"));
}
