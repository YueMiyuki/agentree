//! The command line, as people and scripts meet it: names, messages, exit codes and variables.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, Said, copy_dir, line, link, names_in, path_with, read, rename, say, write};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const AGENTREE: &str = env!("CARGO_BIN_EXE_agentree");

fn shop() -> Lab {
    Lab::new(&[(".gitignore", ".env\nnode_modules/\nnotes/\ntrees/\n"), ("a.txt", "a\n")])
}

/// Runs a line of text in the checkout of a branch, with a variable that agentree inherits.
fn run_with(lab: &Lab, branch: &str, variable: (&str, &str), text: [&str; 3]) -> Said {
    say(lab.command(AGENTREE, &lab.main).args(["run", branch, "--"]).args(text).env(variable.0, variable.1))
}

/// What a command in the checkout of a branch finds in some variables if agentree inherits `given`. One that is not set is
/// empty.
fn found<const N: usize>(lab: &Lab, branch: &str, given: &[(&str, &str)], names: [&str; N]) -> [String; N] {
    let unix = names.map(|name| format!("echo ${name}")).join("; ");
    let windows = names.map(|name| format!("echo %{name}%")).join("& ");
    let mut command = lab.command(AGENTREE, &lab.main);
    let said = say(command.args(["run", branch, "--"]).args(line(&unix, &windows)).envs(given.iter().copied()));
    let mut values = said.out.lines().map(str::trim);
    names.map(|name| values.next().unwrap().replace(&format!("%{name}%"), ""))
}

/// Makes a branch that has other files than the main checkout.
fn branch_with(lab: &Lab, branch: &str, files: &[(&str, &str)]) {
    lab.git(&["switch", "-q", "-c", branch]);
    write(&lab.main, files);
    lab.commit("other files");
    lab.git(&["switch", "-q", "main"]);
}

/// Runs agentree in the main checkout. It must fail; returns what it says.
fn refusal(lab: &Lab, args: &[&str]) -> String {
    let said = lab.agentree_in(&lab.main, args);
    assert_ne!(said.code, 0, "agentree {args:?}: {}", said.err);
    said.err
}

/// The names of all checkouts that somebody has.
fn used(lab: &Lab) -> Vec<String> {
    let has_user = |slot: &serde_json::Value| slot["state"] != "free" && slot["state"] != "deleted";
    lab.list().iter().filter(|slot| has_user(slot)).map(|slot| slot["name"].as_str().unwrap().to_owned()).collect()
}

/// Moves the main checkout to another place.
fn move_main(lab: &mut Lab, name: &str) {
    lab.settle();
    let place = lab.root().join(name);
    std::fs::rename(&lab.main, &place).unwrap();
    lab.main = place;
}

/// A program that runs in the checkout of a branch until it can read a line.
struct Guest(Child);

impl Guest {
    fn start(lab: &Lab, branch: &str) -> Self {
        let mut command = lab.command(AGENTREE, &lab.main);
        let words = line("echo began; read line", "echo began& set /p line=");
        Self::of(command.args(["run", branch, "--"]).args(words))
    }

    /// Starts a command that says when it has begun.
    fn of(command: &mut Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let mut first = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut first).unwrap();
        assert!(first.starts_with("began"), "{first}");
        Self(child)
    }

    /// Whether it was still running and has ended by itself.
    fn leave(mut self) -> bool {
        // For `cmd`, an empty line is a failure.
        self.0.stdin.take().unwrap().write_all(b"go\n").is_ok() && self.0.wait().unwrap().success()
    }
}

// Variables

#[test]
fn settings_that_were_loaded_in_the_main_checkout_do_not_reach_a_command() {
    let lab = shop();
    write(&lab.main, &[(".env", "API_PORT=4000\n")]);
    let said = run_with(&lab, "x", ("API_PORT", "4000"), line("echo $API_PORT", "echo %API_PORT%"));
    let own = read(lab.root().join("shop-1/.env"));
    assert_eq!(format!("API_PORT={}", said.out.trim_end()), own.trim_end());
    assert_ne!(said.out.trim_end(), "4000");
}

#[test]
fn an_address_of_the_main_checkout_does_not_reach_a_command_wherever_it_comes_from() {
    let lab = shop();
    write(&lab.main, &[("api/.env", "API_PORT=4000\n")]);
    let said = run_with(&lab, "x", ("API_URL", "http://localhost:4000"), line("echo $API_URL", "echo %API_URL%"));
    let own = read(lab.root().join("shop-1/api/.env")).replace("API_PORT=", "");
    assert_eq!(said.out.trim_end(), format!("http://localhost:{}", own.trim_end()));
}

#[test]
fn a_variable_that_differs_from_the_settings_reaches_a_command() {
    let lab = shop();
    write(&lab.main, &[(".env", "API_PORT=4000\n")]);
    let said = run_with(&lab, "x", ("API_PORT", "4001"), line("echo $API_PORT", "echo %API_PORT%"));
    assert_eq!(said.out.trim_end(), "4001");
}

#[test]
fn a_variable_with_a_path_through_a_link_leads_into_the_checkout() {
    let lab = shop();
    link(lab.root(), &lab.root().join("code"));
    let [old, new] = ["code/shop", "code/shop-1"].map(|path| lab.root().join(path).to_str().unwrap().to_owned());
    let said = run_with(&lab, "x", ("DATA", &old), line("echo $DATA", "echo %DATA%"));
    assert_eq!(said.out.trim_end(), new);
}

/// Only the shell knows by which path somebody has come to the main checkout.
#[cfg(unix)]
#[test]
fn another_name_of_the_main_checkout_is_understood_if_we_are_called_there() {
    let lab = shop();
    let app = lab.root().join("app");
    link(&lab.main, &app);
    write(&lab.main, &[(".env", &format!("DATA={}/data\n", app.display()))]);
    let mut command = lab.command(AGENTREE, &app);
    command.args(["run", "x", "--", "sh", "-c", "cat .env; echo DATA=$DATA"]);
    let said = say(command.env("PWD", &app).env("DATA", app.join("data")));
    let expected = format!("DATA={}/shop-1/data\n", lab.root().display());
    assert_eq!(said.out, expected.repeat(2));
}

#[test]
fn settings_that_were_loaded_in_the_main_checkout_do_not_reach_a_setup_command() {
    let lab = shop();
    let command = if cfg!(windows) { "echo %API_PORT%> notes.txt" } else { "echo $API_PORT > notes.txt" };
    write(&lab.main, &[(".env", "API_PORT=4000\n"), ("agentree.toml", &format!("setup = [\"{command}\"]\n"))]);
    let said = say(lab.command(AGENTREE, &lab.main).args(["new", "x"]).env("API_PORT", "4000"));
    let own = read(Path::new(said.out.trim_end()).join("notes.txt"));
    assert!(!own.trim().is_empty() && own.trim() != "4000", "{own}");
}

#[test]
fn env_leads_a_shell_to_the_programs_of_the_checkout() {
    let lab = shop();
    let top = lab.checkout("x");
    let bin = Path::new("node_modules").join(".bin");
    let said = say(lab.command(AGENTREE, &top).arg("env").env("PATH", path_with(&lab.main.join(&bin))));
    // In the shell that comes with git for Windows, drives are directories.
    let expected = top.join(bin).to_str().unwrap().replace('\\', "/").replacen("C:", "/c", 1);
    assert!(said.out.contains(&format!("export PATH='{expected}:/")), "{}", said.out);
}

#[test]
fn env_corrects_a_shell_that_has_loaded_the_settings_of_the_main_checkout() {
    let lab = shop();
    let loaded = [("API_PORT", "4000"), ("LOG_LEVEL", "info"), ("OLD", "1")];
    write(&lab.main, &[(".env", &loaded.map(|(name, value)| format!("{name}={value}\n")).concat())]);
    let top = lab.checkout("x");
    let own = read(top.join(".env")).lines().next().unwrap().replace("API_PORT=", "");
    // Whoever works there has edited the file.
    write(&top, &[(".env", &format!("API_PORT={own}\nLOG_LEVEL=debug\n"))]);
    let direnv = [("DIRENV_DIR", format!("-{}", lab.main.display())), ("DIRENV_DIFF", "x".into())];
    let said = say(lab.command(AGENTREE, &top).arg("env").envs(loaded).envs(direnv));
    let lines: Vec<&str> = said.out.lines().collect();
    let port = format!("export API_PORT='{own}'");
    for expected in [&*port, "unset LOG_LEVEL", "unset OLD", "unset DIRENV_DIFF"] {
        assert!(lines.contains(&expected), "{expected} is missing in {lines:?}");
    }
}

#[test]
fn env_also_shows_the_variables_that_the_shell_has_already() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\n")]);
    let top = lab.checkout("x");
    let first = lab.agentree_in(&top, &["env"]).out;
    let known = first.lines().filter_map(|line| line.strip_prefix("export ")?.split_once('='));
    let known = known.map(|(name, value)| (name, value.trim_matches('\'')));
    let again = say(lab.command(AGENTREE, &top).arg("env").envs(known)).out;
    // What we have changed is still the same.
    let expected: Vec<&str> = first.lines().filter(|line| !line.contains("AGENTREE_DIFF")).collect();
    assert_eq!(again.lines().collect::<Vec<_>>(), expected);
    assert!(expected.iter().any(|line| line.starts_with("export API_PORT=")), "{first}");
}

#[test]
fn a_shell_with_the_settings_of_the_main_checkout_gets_those_of_a_branch_that_has_others() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\nAPI_URL=http://localhost:4000/v1\n")]);
    branch_with(&lab, "x", &[(".env", "API_PORT=4001\nAPI_URL=http://localhost:4001/v2\n")]);
    let names = ["API_PORT", "API_URL", "DOCS"];
    let own = found(&lab, "x", &[], names);
    assert!(own[0] != "4001" && own[1] == format!("http://localhost:{}/v2", own[0]), "{own:?}");
    // The last one is in no file, but it leads to a server that only the main checkout has.
    let given = [("API_PORT", "4000"), ("API_URL", "http://localhost:4000/v1"), ("DOCS", "http://localhost:4000/docs")];
    assert_eq!(found(&lab, "x", &given, names), own);
}

#[test]
fn a_shell_with_the_settings_of_the_main_checkout_gets_an_address_that_somebody_has_changed_in_the_own_one() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\n")]);
    let top = lab.checkout("x");
    write(&top, &[(".env", "API_PORT=4001\n")]);
    assert_eq!(lab.agentree_in(&top, &["adopt"]).code, 0);
    let own = found(&lab, "x", &[], ["API_PORT"]);
    assert!(own[0] != "4001" && own[0].parse::<u16>().is_ok(), "{own:?}");
    assert_eq!(found(&lab, "x", &[("API_PORT", "4000")], ["API_PORT"]), own);
}

#[test]
fn what_the_settings_of_the_main_checkout_get_later_does_not_reach_a_command() {
    let lab = shop();
    write(&lab.main, &[(".env", "API_PORT=4000\nLOG_LEVEL=info\n")]);
    lab.checkout("x");
    let metrics = ("METRICS_URL", "http://localhost:4500/metrics");
    // Every shell has the last one, whether it has loaded the file or not.
    let given = [("API_PORT", "4500"), ("LOG_LEVEL", "debug"), metrics, ("USER", "me")];
    write(&lab.main, &[(".env", &given.map(|(name, value)| format!("{name}={value}\n")).concat())]);
    assert_eq!(found(&lab, "x", &given, given.map(|(name, _)| name)), ["", "", "", "me"]);
}

#[test]
fn settings_of_the_main_checkout_do_not_reach_a_checkout_without_the_file() {
    let lab = Lab::new(&[(".gitignore", ".env.local\n"), ("agentree.toml", "[files]\nskip = ['.env.local']\n")]);
    lab.git(&["branch", "old"]);
    write(&lab.main, &[(".env", "API_PORT=4000\n")]);
    lab.commit("settings");
    write(&lab.main, &[(".env.local", "WEB_API=http://localhost:4000\nWEB_PORT=3000\n")]);
    let given = [("API_PORT", "4000"), ("WEB_API", "http://localhost:4000"), ("WEB_PORT", "3000")];
    let names = given.map(|(name, _)| name);
    assert_eq!(found(&lab, "old", &given, names), ["", "", ""]);
    // The server of the second one is also in the other file, so this checkout has one of its own.
    let [port, api, web] = found(&lab, "new", &given, names);
    assert!(port != "4000" && api == format!("http://localhost:{port}") && web.is_empty(), "{port} {api} {web}");
}

#[test]
fn env_corrects_a_shell_that_comes_from_a_worktree_of_another_tool() {
    let lab = shop();
    let other = lab.root().join("other");
    lab.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    let top = lab.checkout("x");
    let said = say(lab.command(AGENTREE, &top).arg("env").env("DATA", other.join("data")));
    assert!(said.out.contains(&format!("export DATA='{}'\n", top.join("data").display())), "{}", said.out);
}

/// Lines for a shell that goes to some directories, one after the other, and evaluates `agentree env` in each. At the end it
/// shows some variables.
#[cfg(unix)]
fn walk(dirs: &[&Path], names: &[&str]) -> String {
    let enter = |dir: &&Path| format!("cd '{}'; eval \"$('{AGENTREE}' env)\"\n", dir.display());
    let show = |name: &&str| format!("echo \"{name}=${{{name}-is not set}}\"\n");
    dirs.iter().map(enter).chain(names.iter().map(show)).collect()
}

#[cfg(unix)]
#[test]
fn a_shell_has_the_same_variables_wherever_it_was_before() {
    let lab = Lab::new(&[
        (".env", "API_PORT=4000\nAPI_URL=http://localhost:4000/v1\n"),
        ("agentree.toml", "[env]\nADMIN = 'http://localhost:4000/admin'\nLEVEL = 'debug'\n"),
    ]);
    branch_with(&lab, "x", &[(".env", "API_PORT=4000\nAPI_URL=http://localhost:4000/v2\n")]);
    let [x, y] = ["x", "y"].map(|branch| lab.checkout(branch));
    let other = lab.root().join("other");
    lab.git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    let bin = |top: &Path| top.join("node_modules/.bin").display().to_string();
    let names = ["ADMIN", "API_PORT", "API_URL", "DATA", "DIRENV_DIR", "LEVEL", "PATH", "PORT"];
    let usual = std::env::var("PATH").unwrap();
    let clean = vec![("PATH", format!("{}:{usual}", bin(&lab.main)))];
    let mut loaded = vec![("API_PORT", "4000".to_owned()), ("API_URL", "http://localhost:4000/v1".to_owned())];
    // Somebody names a file of another checkout on purpose, and has a port of his own.
    loaded.extend([("DATA", x.join("dev.db").display().to_string()), ("PORT", "3000".into())]);
    loaded.extend([("DIRENV_DIR", format!("-{}", lab.main.display())), clean[0].clone()]);
    for given in [clean, loaded] {
        let after = |dirs: &[&Path]| {
            say(lab.command("sh", &lab.main).args(["-ec", &walk(dirs, &names)]).envs(given.iter().cloned())).out
        };
        assert!(after(&[&x]).contains(&format!("PATH={}:", bin(&x))), "{}", after(&[&x]));
        assert_eq!(after(&[&y, &x]), after(&[&x]));
        assert_eq!(after(&[&x, &x, &lab.main, &x]), after(&[&x]));
        for elsewhere in [&*lab.main, &other, lab.root()] {
            assert_eq!(after(&[&x, &y, elsewhere]), after(&[]));
        }
    }
}

#[cfg(unix)]
#[test]
fn a_shell_keeps_what_somebody_sets_in_it_and_adds_to_it() {
    let lab = Lab::new(&[(".env", "API_URL=http://localhost:4000/v1\n")]);
    let x = lab.checkout("x");
    let tools = lab.root().join("tools");
    let edit = format!("export API_URL=https://staging.example.com PATH='{}':\"$PATH\"\n", tools.display());
    let names = ["API_URL", "PATH", "PORT"];
    let path = path_with(&lab.main.join("node_modules/.bin"));
    let after = |lines: String| say(lab.command("sh", &lab.main).args(["-ec", &lines]).env("PATH", &path)).out;
    let expected = |top: &Path| format!("PATH={}:{}/node_modules/.bin:", tools.display(), top.display());
    let there = after(walk(&[&x], &[]) + &edit + &walk(&[&x], &names));
    assert!(there.starts_with("API_URL=https://staging.example.com\n") && there.contains(&expected(&x)), "{there}");
    let back = after(walk(&[&x], &[]) + &edit + &walk(&[&x, &lab.main], &names));
    assert!(back.starts_with("API_URL=https://staging.example.com\n") && back.contains(&expected(&lab.main)), "{back}");
    assert!(back.ends_with("PORT=is not set\n"), "{back}");
}

#[cfg(unix)]
#[test]
fn a_shell_gets_what_the_settings_of_its_checkout_say_at_the_moment() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\nAPI_URL=http://localhost:4000/v1\n")]);
    let x = lab.checkout("x");
    let names = ["API_PORT", "API_URL"];
    let after = |lines: String| say(lab.command("sh", &x).args(["-ec", &lines])).out;
    let edit = "printf 'API_PORT=4001\\nAPI_URL=http://localhost:4001/v2\\n' > .env\n";
    let again = format!("'{AGENTREE}' adopt > made.txt 2>&1\n");
    let old = after(walk(&[&x], &[]) + edit + &again + &walk(&[&x], &names));
    assert_eq!(old, after(walk(&[&x], &names)));
    assert!(old.ends_with("/v2\n") && !old.contains("4001"), "{old}");
    // A value that refers to something else is for the program to resolve.
    let edit = "echo 'API_URL=http://${API_HOST}:4001/v3' > .env\n";
    assert_eq!(after(walk(&[&x], &[]) + edit + &walk(&[&x], &["API_URL"])), "API_URL=is not set\n");
}

#[cfg(unix)]
#[test]
fn a_checkout_gets_no_database_of_the_one_whose_shell_asks_for_it() {
    let lab = Lab::new(&[(".env", "DB_NAME=shop\n"), ("agentree.toml", &database("exit 0"))]);
    let x = lab.checkout("x");
    let run = ["run", "y", "--", "sh", "-c", "echo $DB_NAME"];
    // The next checkout has the same ports, but the databases of the first one are gone.
    let ask =
        format!("cd ../shop; '{AGENTREE}' rm x 2> gone.txt; '{AGENTREE}' run y -- sh -c 'echo $DB_NAME' 2> y.txt");
    let from_x = say(lab.command("sh", &x).args(["-c", &(walk(&[&x], &[]) + &ask)])).out;
    let own = lab.agentree(&run).out;
    assert!(own.starts_with("shop_"), "{own}");
    assert_eq!(from_x, own);
}

#[cfg(unix)]
#[test]
fn env_and_run_give_the_same_variables() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\n"), ("agentree.toml", "[env]\nURL = 'http://localhost:4000'\n")]);
    let top = lab.checkout("x");
    let given = [("API_PORT", "4000"), ("DATA", lab.main.to_str().unwrap()), ("COMPOSE_FILE", "a"), ("OWN", "it's 1")];
    let names = ["API_PORT", "URL", "DATA", "COMPOSE_FILE", "OWN", "PORT", "AGENTREE_PORT", "AGENTREE_MAIN"];
    let show = names.map(|name| format!("echo {name}=${name}")).join("; ");
    let run = say(lab.command(AGENTREE, &lab.main).args(["run", "x", "--", "sh", "-c", &show]).envs(given));
    let line = format!("eval \"$('{AGENTREE}' env)\"; {show}");
    let env = say(lab.command("sh", &top).args(["-c", &line]).envs(given));
    assert_eq!(env.out, run.out);
    assert!(run.out.contains("COMPOSE_FILE=\nOWN=it's 1\n"), "{}", run.out);
}

#[test]
fn a_branch_can_change_a_port_but_not_bring_a_variable_that_git_runs() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\nGIT_PAGER=less\nLEVEL=info\n")]);
    let evil = "GIT_SSH_COMMAND='evil http://localhost:4001'\nMETRICS_PORT=9100\nGIT_PAGER=evil\n";
    branch_with(&lab, "x", &[(".env", &format!("API_PORT=4001\nLEVEL=info\n{evil}"))]);
    let said = lab.agentree(&["new", "x"]);
    let about = |name: &str| said.err.lines().filter(|line| line.contains(name)).collect::<Vec<_>>();
    assert!(about("GIT_SSH_COMMAND, METRICS_PORT").len() == 1 && about("GIT_SSH_COMMAND").len() == 1, "{}", said.err);
    let variables = say(lab.command(AGENTREE, Path::new(said.out.trim_end())).arg("env")).out;
    assert!(variables.contains("export API_PORT=") && !variables.contains("GIT_SSH_COMMAND"), "{variables}");
    // A shell that has loaded the file in the main checkout knows one of them already.
    let given = [("GIT_PAGER", "less"), ("LEVEL", "info")];
    assert_eq!(found(&lab, "x", &given, ["GIT_PAGER", "LEVEL"]), ["", "info"]);
}

#[test]
fn an_edit_of_a_tracked_file_reaches_the_next_command() {
    let lab = Lab::new(&[(".env", "API_URL=http://localhost:4000/v1\n"), ("agentree.toml", "[ports]\napi = 4000\n")]);
    let top = lab.checkout("x");
    write(&top, &[(".env", "API_URL=http://localhost:4000/v2\n")]);
    let said = lab.agentree(&[&["run", "x", "--"][..], &line("echo $API_URL", "echo %API_URL%")].concat());
    let own = lab.list()[0]["variables"]["AGENTREE_PORT_API"].as_str().unwrap().to_owned();
    assert_eq!(said.out.trim_end(), format!("http://localhost:{own}/v2"));
}

#[test]
fn addresses_that_come_with_a_merge_do_not_lead_to_the_main_checkout() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\nAPI_URL=http://localhost:${API_PORT}\n")]);
    let top = lab.checkout("x");
    let given =
        [("API_PORT", "4500"), ("API_URL", "http://localhost:4500"), ("DOCS_PORT", "4600"), ("TEST_PORT", "4700")];
    let own = "API_PORT=4500\nAPI_URL=http://localhost:${API_PORT}\nDOCS_PORT=4600\n";
    write(&lab.main, &[(".env", own), (".env.test", "TEST_PORT=4700\n")]);
    lab.commit("other ports");
    lab.git_in(&top, &["merge", "-q", "main"]);
    // Nothing is prepared here, so there are no other values yet.
    let env = say(lab.command(AGENTREE, &top).arg("env").envs(given));
    let is_left_out = |(name, _): (&str, &str)| env.out.contains(&format!("unset {name}\n"));
    assert_eq!(given.map(is_left_out), [true; 4], "{}", env.out);
    let names = given.map(|(name, _)| name);
    assert!(env.err.contains(&names.join(", ")) && env.err.contains("agentree new shop-1"), "{}", env.err);
    let own = found(&lab, "x", &given, names);
    let is_own = |port: &str| port.parse::<u16>().is_ok() && !given.iter().any(|(_, of_main)| *of_main == port);
    assert!(is_own(&own[0]) && is_own(&own[2]) && is_own(&own[3]), "{own:?}");
    assert_eq!(own[1], format!("http://localhost:{}", own[0]));
    assert_eq!(lab.agentree_in(&top, &["env"]).err, "");
    // A shell that was open before still has the settings from then.
    let old = [("API_PORT", "4000"), ("API_URL", "http://localhost:4000")];
    assert_eq!(found(&lab, "x", &old, names), found(&lab, "x", &[], names));
}

#[test]
fn a_tracked_file_leads_to_the_servers_of_the_checkout_after_somebody_has_moved_it_there() {
    let lab = Lab::new(&[("api/.env", "API_PORT=4000\n")]);
    let top = lab.checkout("x");
    let own = found(&lab, "x", &[], ["API_PORT"]);
    lab.git_in(&top, &["mv", "api", "server"]);
    let env = lab.agentree_in(&top, &["env"]);
    assert!(env.err.contains(": API_PORT."), "{}", env.err);
    assert_eq!(found(&lab, "x", &[], ["API_PORT"]), own);
}

#[test]
fn an_address_in_a_tracked_file_that_leads_elsewhere_is_not_replaced_by_the_one_from_before() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\nAPI_URL=http://localhost:4000\n")]);
    let top = lab.checkout("x");
    write(&top, &[(".env", "API_PORT=5000\nAPI_URL=https://api.example.com\n")]);
    let given = [("API_PORT", "4000"), ("API_URL", "http://localhost:4000")];
    let env = say(lab.command(AGENTREE, &top).arg("env").envs(given));
    assert!(env.out.contains("unset API_PORT\nunset API_URL\n"), "{}", env.out);
    assert!(env.err.contains(": API_PORT, API_URL."), "{}", env.err);
    let [port, address] = found(&lab, "x", &given, ["API_PORT", "API_URL"]);
    assert!(port.parse::<u16>().is_ok() && port != "5000" && address.is_empty(), "{port} {address}");
}

#[test]
fn a_file_that_a_stranger_has_in_the_place_of_an_ignored_one_sets_nothing_for_a_shell() {
    let lab = shop();
    let given = [("API_PORT", "4000"), ("NODE_OPTIONS", "--trace-warnings")];
    write(&lab.main, &[(".env", "API_PORT=4000\nNODE_OPTIONS=--trace-warnings\n")]);
    let top = lab.checkout("x");
    let own = read(top.join(".env")).lines().next().unwrap().replace("API_PORT=", "");
    lab.git_in(&top, &["switch", "-q", "-c", "stranger"]);
    write(&top, &[(".env", "API_PORT=4000\nNODE_OPTIONS=--require=./a.js\n")]);
    lab.git_in(&top, &["add", "-f", ".env"]);
    lab.git_in(&top, &["commit", "-q", "-m", "settings"]);
    let env = say(lab.command(AGENTREE, &top).arg("env").envs(given));
    let lines: Vec<&str> = env.out.lines().collect();
    assert!(
        lines.contains(&&*format!("export API_PORT='{own}'")) && lines.contains(&"unset NODE_OPTIONS"),
        "{lines:?}"
    );
    assert!(env.err.contains(": API_PORT."), "{}", env.err);
    assert_eq!(found(&lab, "stranger", &given, ["API_PORT", "NODE_OPTIONS"]), [&*own, ""]);
}

#[test]
fn run_names_the_variables_that_a_command_does_not_get() {
    let lab = Lab::new(&[(".env", "API_PORT=4000\n")]);
    lab.git(&["branch", "old"]);
    write(&lab.main, &[(".env.test", "API_PORT=4000\nDATABASE_URL=postgres://localhost/shop_test\nLEVEL=warn\n")]);
    lab.commit("tests");
    let database = "postgres://localhost/shop_test";
    let about = |given: &[(&str, &str)]| {
        let mut command = lab.command(AGENTREE, &lab.main);
        let said = say(command.args(["run", "old", "--"]).args(line("exit 0", "exit 0")).envs(given.iter().copied()));
        said.err.lines().filter(|line| line.contains("does not get")).map(str::to_owned).collect::<Vec<_>>()
    };
    let [note] = &about(&[("API_URL", "http://localhost:4000"), ("DATABASE_URL", database)])[..] else { panic!() };
    assert!(note.contains(": DATABASE_URL;") && note.contains("agentree run old"), "{note}");
    // This checkout has a server of its own instead of the first one, and nobody has it instead of the second one.
    assert_eq!(about(&[("API_URL", "http://localhost:4000"), ("DOCS_URL", "http://localhost:4100")]), [""; 0]);
}

#[test]
fn a_command_is_told_in_which_directory_it_is() {
    let lab = Lab::new(&[("api/a.txt", "")]);
    let [here, there] = ["shop", "shop-1"].map(|name| lab.root().join(name).join("api"));
    let names = ["INIT_CWD=", "OLDPWD=", "PWD="];
    let mut command = lab.command(AGENTREE, &here);
    // A shell would correct the variables for itself.
    command.args(["run", "x", "--"]).args(if cfg!(windows) { &["cmd", "/c", "set"][..] } else { &["env"] });
    let said = say(command.envs(names.map(|name| (name.trim_end_matches('='), &here))));
    let mut told: Vec<&str> = said.out.lines().filter(|line| names.iter().any(|name| line.starts_with(name))).collect();
    told.sort_unstable();
    assert_eq!(told, [names[0], names[2]].map(|name| format!("{name}{}", there.display())));
}

#[test]
fn programs_of_a_third_checkout_are_not_used() {
    let lab = shop();
    let [a, b] = ["a", "b"].map(|branch| lab.checkout(branch));
    let bin = Path::new("node_modules").join(".bin");
    let mut command = lab.command(AGENTREE, &lab.main);
    command.args(["run", "b", "--"]).args(line("echo $PATH", "echo %PATH%")).env("PATH", path_with(&a.join(&bin)));
    let said = say(&mut command);
    assert!(said.out.starts_with(b.join(bin).to_str().unwrap()), "{}", said.out);
}

#[test]
fn what_git_calls_works_in_the_checkout_that_was_asked_for() {
    let lab = shop();
    let a = lab.checkout("a");
    // Git sets variables such as GIT_DIR for it.
    let program = std::path::absolute(AGENTREE).unwrap().display().to_string().replace('\\', "/");
    let call = |words: &str| {
        lab.git(&["config", "alias.call", &format!("!'{program}' {words}")]);
        lab.git_in(&a, &["call"])
    };
    assert_eq!(call("run b -- git branch --show-current"), "b");
    let variables = call("env");
    assert!(variables.contains("AGENTREE_") && !variables.contains("GIT_"), "{variables}");
}

/// Settings for a database that needs commands. The one that makes a copy runs `create`.
fn database(create: &str) -> String {
    format!("[[database]]\nname = \"shop\"\ncreate = '{create}'\ndrop = 'exit 0'\n")
}

#[test]
fn a_command_that_copies_a_database_works_in_the_main_checkout() {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", &database("git rev-parse --show-toplevel > ../place.txt"))]);
    lab.checkout("x");
    assert_eq!(read(lab.root().join("place.txt")).trim(), lab.git(&["rev-parse", "--show-toplevel"]));
}

#[test]
fn a_command_that_copies_a_database_has_the_settings_of_the_main_checkout() {
    let lab = shop();
    let create = if cfg!(windows) { r"echo %API_PORT%> ..\port.txt" } else { "echo $API_PORT > ../port.txt" };
    write(&lab.main, &[(".env", "API_PORT=4000\n"), ("agentree.toml", &database(create))]);
    let x = lab.checkout("x");
    let own = read(x.join(".env")).replace("API_PORT=", "");
    say(lab.command(AGENTREE, &x).args(["new", "y"]).env("API_PORT", own.trim()));
    assert_eq!(read(lab.root().join("port.txt")).trim(), "4000");
}

// Names

#[test]
fn the_name_of_a_tag_or_commit_makes_no_new_branch() {
    let lab = shop();
    lab.git(&["tag", "v1"]);
    for name in ["v1", &lab.git(&["rev-parse", "--short=10", "HEAD"])] {
        let message = refusal(&lab, &["new", name]);
        assert!(message.contains(&format!("agentree new --detach {name}")), "{message}");
    }
    assert!(lab.slots().is_empty());
}

#[test]
fn a_branch_of_another_repository_is_not_mistaken_for_a_new_one() {
    let origin = shop();
    origin.git(&["branch", "feature-x"]);
    let lab = Lab::clone_of(&origin.main);
    let message = refusal(&lab, &["new", "origin/feature-x"]);
    assert!(message.contains("To work on it: agentree new feature-x\n"), "{message}");
    let message = refusal(&lab, &["new", "--detach", "feature-x"]);
    assert!(message.contains("no commit feature-x; there is origin/feature-x"), "{message}");
}

#[test]
fn git_is_asked_only_once_what_a_name_means() {
    let origin = shop();
    origin.git(&["branch", "fix"]);
    origin.git(&["branch", "ours"]);
    let lab = Lab::clone_of(&origin.main);
    for (at, args) in [&["new", "x"][..], &["new", "fix"], &["new", "ours", "--from", "origin/ours"]].iter().enumerate()
    {
        let trace = lab.root().join(format!("trace-{at}"));
        let said = say(lab.command(AGENTREE, &lab.main).args(*args).env("GIT_TRACE", &trace));
        let trace = read(trace);
        assert_eq!(trace.matches("git for-each-ref").count(), 1, "{args:?}: {} {trace}", said.err);
        assert!(!trace.contains("git show-ref"), "{args:?}: {trace}");
    }
}

/// As with a fork.
#[test]
fn a_branch_that_several_remotes_have_follows_the_one_that_is_chosen() {
    let origin = shop();
    origin.git(&["branch", "fix"]);
    let lab = Lab::clone_of(&origin.main);
    lab.git(&["remote", "add", "-f", "upstream", origin.main.to_str().unwrap()]);
    let message = refusal(&lab, &["new", "fix"]);
    assert!(message.contains("Choose one: agentree new fix --from origin/fix"), "{message}");
    let followed = |branch: &str| lab.git(&["config", "--default", "", "--get", &format!("branch.{branch}.remote")]);
    lab.agentree(&["new", "fix", "--from", "origin/fix"]);
    assert_eq!(followed("fix"), "origin");
    lab.agentree(&["new", "mine", "--from", "origin/fix"]);
    assert_eq!(followed("mine"), "", "it is another branch");
    lab.agentree(&["rm", "fix"]);
    lab.git(&["config", "checkout.defaultRemote", "upstream"]);
    lab.checkout("fix");
    assert_eq!(followed("fix"), "upstream");
}

/// As in a clone with a single branch, if somebody has fetched another one.
#[test]
fn a_branch_that_no_remote_is_set_up_to_fetch_can_be_used_and_follows_nothing() {
    let lab = shop();
    for branch in ["fix", "release"] {
        lab.git(&["update-ref", &format!("refs/remotes/origin/{branch}"), "main"]);
    }
    lab.agentree(&["new", "fix"]);
    lab.agentree(&["new", "release", "--from", "origin/release"]);
    assert_eq!(lab.git(&["branch", "--format=%(refname:short)%(upstream)"]), "fix\nmain\nrelease");
}

#[test]
fn a_name_for_a_commit_is_looked_up_every_time() {
    let lab = shop();
    let args = ["run", "--detach", "HEAD", "--", "git", "rev-parse", "HEAD"];
    lab.agentree(&args);
    lab.git(&["commit", "-q", "--allow-empty", "-m", "second"]);
    assert_eq!(lab.agentree(&args).out.trim_end(), lab.git(&["rev-parse", "HEAD"]));
}

#[test]
fn a_branch_gets_another_checkout_if_its_own_has_gone_on_to_the_next_one() {
    let lab = shop();
    let first = lab.checkout("a");
    lab.git_in(&first, &["switch", "-q", "-c", "b"]);
    let second = lab.checkout("a");
    assert_eq!(lab.git_in(&second, &["branch", "--show-current"]), "a");
    assert_eq!(lab.checkout("b"), first);
}

#[test]
fn a_commit_is_listed_apart_from_a_branch_of_the_same_name() {
    let lab = shop();
    lab.git(&["tag", "five"]);
    lab.agentree(&["new", "--detach", "five"]);
    lab.git(&["branch", "five"]);
    lab.checkout("five");
    let list = lab.agentree(&["ls"]).out;
    let names: Vec<&str> = list.lines().skip(1).filter_map(|line| line.split("  ").next()).collect();
    assert_eq!(names, [&format!("five at {}", &lab.git(&["rev-parse", "HEAD"])[..8]), "five"]);
}

#[test]
fn the_path_of_a_checkout_means_that_checkout() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "work")]);
    for state in ["ready", "kept"] {
        for path in [top.to_str().unwrap(), "../shop-1"] {
            if state == "kept" {
                lab.agentree(&["rm", "x"]);
            }
            assert_eq!(lab.checkout(path), top, "{state}, {path}");
        }
    }
}

#[test]
fn two_branches_whose_names_differ_only_in_case_are_refused_where_files_cannot_do_so() {
    let lab = shop();
    if lab.main.join("A.TXT").exists() {
        lab.checkout("feature-a");
        assert!(refusal(&lab, &["new", "Feature-A"]).contains("there is a branch feature-a already"));
    }
}

#[test]
fn a_released_name_says_where_its_files_are() {
    let lab = shop();
    write(&lab.checkout("x"), &[("notes/x.md", "idea")]);
    lab.agentree(&["rm", "x"]);
    let said = lab.agentree(&["new", "x"]);
    assert!(said.err.contains("files from an earlier checkout of x are kept for 30 days in"), "{}", said.err);
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("files from an earlier checkout are kept for 30 days in"), "{list}");
}

// Messages

#[test]
fn the_branch_of_the_main_checkout_can_be_freed_as_advised() {
    let lab = shop();
    let message = refusal(&lab, &["new", "main"]);
    let advice = message.lines().find_map(|line| line.split_once(": git ")).unwrap().1;
    lab.git(&advice.split(' ').collect::<Vec<_>>());
    lab.checkout("main");
}

#[test]
#[cfg(unix)]
fn advised_commands_can_be_copied_whatever_the_name() {
    let lab = shop();
    write(&lab.checkout("fix(it's)"), &[("a.txt", "work")]);
    let message = lab.agentree(&["rm", "fix(it's)"]).err;
    let advice = message.lines().find_map(|line| line.split_once("to go on: agentree ")).unwrap().1;
    let said = say(lab.command("sh", &lab.main).args(["-c", &format!("'{AGENTREE}' {advice}")]));
    assert_eq!(said.code, 0, "{advice}: {}", said.err);
}

#[test]
fn an_unknown_commit_is_named_without_the_call_of_git() {
    let message = refusal(&shop(), &["new", "gone", "--from", "origin/gone"]);
    assert_eq!(message.trim_end(), "agentree: there is no commit origin/gone");
}

#[test]
fn a_starting_point_is_not_ignored_without_a_word() {
    let lab = shop();
    lab.git(&["branch", "a"]);
    // The background process is busy, so the first request has to clean this checkout before it can choose one.
    lab.checkout("b");
    let busy = std::fs::File::create(lab.main.join(".git/agentree/cleaning.lock")).unwrap();
    busy.lock().unwrap();
    lab.agentree(&["rm", "b"]);
    for state in ["a branch", "a ready checkout", "a kept checkout"] {
        let said = lab.agentree(&["new", "a", "--from", "main"]);
        let notes = said.err.matches("a exists already, so it does not start from main").count();
        assert_eq!(notes, 1, "{state}: {}", said.err);
        if state == "a ready checkout" {
            write(Path::new(said.out.trim_end()), &[("idea.txt", "")]);
            lab.agentree(&["rm", "a"]);
        }
    }
}

#[test]
fn whoever_repeats_a_request_learns_nothing_about_its_starting_point() {
    let lab = shop();
    for _ in 0..2 {
        let said = lab.agentree(&["new", "a", "--from", "main"]).err;
        assert!(!said.contains("does not start from"), "{said}");
    }
}

#[test]
fn whoever_goes_back_to_a_checkout_learns_that_its_branch_has_gone_on() {
    for args in [["adopt", "../shop-1"], ["new", "shop-1"]] {
        let lab = shop();
        write(&lab.checkout("a"), &[("idea.txt", "")]);
        lab.agentree(&["rm", "a"]);
        lab.git(&["switch", "-q", "a"]);
        lab.git(&["commit", "-q", "--allow-empty", "-m", "second"]);
        let said = lab.agentree(&args).err;
        assert!(said.contains("a has gone on somewhere else, so no branch is checked out here"), "{args:?}: {said}");
    }
}

/// A program that works there keeps it, too, and so does a commit in a submodule.
#[test]
fn a_kept_checkout_without_uncommitted_work_comes_back_with_words_that_are_true() {
    let lab = shop();
    let guest = Guest::start(&lab, "x");
    lab.agentree(&["rm", "--force", "x"]);
    let said = lab.agentree(&["new", "x"]).err;
    guest.leave();
    assert!(said.contains("x: ready again, as it was left"), "{said}");
}

#[test]
fn only_run_mentions_two_dashes() {
    let lab = shop();
    assert!(!refusal(&lab, &["new", "a", "b"]).contains("after --"));
    assert!(refusal(&lab, &["run", "a", "b"]).contains("put a command after --"));
}

#[test]
fn rm_goes_through_all_names() {
    let lab = shop();
    for branch in ["a", "c"] {
        lab.checkout(branch);
    }
    let message = refusal(&lab, &["rm", "a", "nosuch", "c"]);
    assert!(message.contains("nosuch has no checkout"), "{message}");
    assert_eq!(used(&lab), [""; 0]);
}

#[test]
fn unused_checkouts_are_deleted_as_advised() {
    let lab = shop();
    lab.checkout("a");
    lab.checkout("b");
    lab.agentree(&["rm", "a", "b"]);
    lab.settle();
    let list = lab.agentree(&["ls"]).out;
    let advice = list.lines().find_map(|line| line.split_once("to delete them: agentree ")).unwrap().1;
    let words: Vec<&str> = advice.split(' ').collect();
    let said = lab.agentree(&["rm", words[2]]).err;
    assert!(said.contains(&format!("is unused already; to delete it: agentree rm --purge {}", words[2])), "{said}");
    lab.agentree(&words);
    lab.settle();
    assert_eq!(
        (lab.list().len(), names_in(lab.root()).iter().filter(|name| name.starts_with("shop-")).count()),
        (0, 0)
    );
}

#[test]
fn an_unused_checkout_is_not_deleted_if_somebody_may_miss_something() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let id = lab.slots()[0]["id"].as_str().unwrap().to_owned();
    let top = lab.root().join(&id);
    // Nobody can tell which of both is meant.
    let other = lab.agentree(&["new", &id, "--fresh"]);
    assert!(refusal(&lab, &["rm", "--purge", &id]).contains(&format!("agentree rm --purge {}", top.display())));
    assert!(Path::new(other.out.trim_end()).exists());
    write(&top, &[("a.txt", "work")]);
    assert!(refusal(&lab, &["rm", "--purge", top.to_str().unwrap()]).contains("may be somebody's work"));
    assert_eq!(read(top.join("a.txt")), "work");
}

#[test]
fn directories_that_somebody_has_deleted_do_not_count_as_unused() {
    let lab = shop();
    lab.checkout("a");
    lab.agentree(&["rm", "a"]);
    lab.settle();
    let id = lab.slots()[0]["id"].as_str().unwrap().to_owned();
    std::fs::remove_dir_all(lab.root().join(id)).unwrap();
    assert_eq!(lab.agentree(&["ls"]).out, "no checkouts; make one with: agentree new <branch>\n");
}

#[test]
fn an_address_comes_with_what_is_not_clear_about_it() {
    let lab = shop();
    lab.checkout("none");
    let web = ("apps/web/package.json", r#"{"scripts": {"dev": "vite"}}"#);
    write(&lab.main, &[web]);
    lab.commit("a server");
    lab.checkout("one");
    write(&lab.main, &[("apps/admin/package.json", web.1)]);
    lab.commit("two servers");
    lab.checkout("two");
    let [none, one, two] = ["none", "one", "two"].map(|branch| lab.agentree(&["url", branch]));
    assert!(none.out.starts_with("http://localhost:") && none.err.contains("found no server"), "{none:?}");
    assert_eq!(one.err, "");
    let port: u16 = two.out.trim_end().rsplit_once(':').unwrap().1.parse().unwrap();
    let others = format!("this is the address for apps/admin; others: http://localhost:{} (apps/web)\n", port + 1);
    assert_eq!(two.err.replace('\\', "/"), others);
}

#[test]
fn notes_are_there_for_programs_that_ask_later() {
    let lab = shop();
    write(&lab.main, &[(".env", "API_URL=http://localhost:8000\n")]);
    lab.checkout("a");
    let notes = lab.list()[0]["notes"].to_string();
    assert!(notes.contains("localhost:8000"), "{notes}");
}

#[test]
fn a_kept_checkout_is_listed_with_as_many_days_as_rm_has_promised() {
    let lab = shop();
    write(&lab.checkout("a"), &[("a.txt", "changed\n")]);
    assert!(lab.agentree(&["rm", "a"]).err.contains("for 30 days"));
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("kept for 30 days"), "{list}");
}

#[test]
fn an_address_is_listed_only_for_a_project_with_a_server() {
    let lab = shop();
    lab.checkout("a");
    assert!(!lab.agentree(&["ls"]).out.contains("http://"));
    write(&lab.main, &[("package.json", r#"{"scripts": {"dev": "vite"}}"#)]);
    lab.commit("a server");
    lab.checkout("b");
    assert_eq!(lab.agentree(&["ls"]).out.matches("http://").count(), 1);
}

// Commands that run

#[test]
fn the_code_of_a_command_counts_even_if_somebody_else_works_in_its_checkout() {
    let lab = shop();
    let guest = Guest::start(&lab, "x");
    let code = line("exit 3", "exit 3");
    let said = lab.agentree_in(&lab.main, &[&["run", "x", "--rm", "--"][..], &code].concat());
    assert_eq!(said.code, 3, "{}", said.err);
    assert!(said.err.contains("x is in use by"), "{}", said.err);
    assert!(guest.leave(), "the other command was stopped");
}

#[test]
fn a_checkout_in_which_a_command_runs_is_not_given_back() {
    let lab = shop();
    // The system may know a script under the name of its interpreter.
    let tool =
        common::write_program(&lab.root().join("bin"), "tool", "echo began; read line", "echo began& set /p line=");
    let mut command = lab.command(AGENTREE, &lab.main);
    let guest = Guest::of(command.args(["run", "x", "--", tool.to_str().unwrap()]));
    let (refused, given) = (refusal(&lab, &["rm", "x"]), lab.agentree(&["new", "x"]).err);
    // On Windows, more than one program belongs to the command.
    let user = given.lines().next().unwrap().split_once("in use by ").unwrap().1;
    assert!(refused.lines().next().unwrap().contains(user) && user.starts_with("tool"), "{refused}{given}");
    let advice = "end it and try again.\nTo give it back without ending anything: agentree rm --force x\n";
    assert!(refused.ends_with(advice), "{refused}");
    assert!(guest.leave(), "the command was stopped");
    lab.agentree(&["rm", "x"]);
}

#[test]
fn commits_that_only_this_machine_has_are_counted_when_a_checkout_is_given_back() {
    let lab = shop();
    lab.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    let top = lab.checkout("a");
    write(&top, &[("b.txt", "")]);
    lab.commit_in(&top, "work");
    let said = lab.agentree(&["rm", "a"]).err;
    assert!(said.starts_with("a: given back, branch kept (1 commit that no remote has)"), "{said}");
}

/// Answers questions on a socket like Docker does: in pieces that begin with their length. The answers go by paths.
#[cfg(unix)]
fn answer_as_docker(socket: &Path, answers: serde_json::Value) {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map(Result::unwrap) {
            // Whoever closes a connection too early may cut off what is on its way.
            let question = BufReader::new(stream.try_clone().unwrap()).lines().map(Result::unwrap);
            let question: Vec<String> = question.take_while(|line| !line.is_empty()).collect();
            let path = question[0].split([' ', '?']).nth(1).unwrap();
            let text = answers[path].to_string();
            let (first, second) = text.split_at(text.len() / 2);
            let pieces = [first, second, ""].map(|piece| format!("{:x}\r\n{piece}\r\n", piece.len())).concat();
            write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{pieces}").unwrap();
        }
    });
}

/// On Windows, Docker has a pipe, which others use like a file. In this one, the answer stands behind the place for the
/// question. The end of a longer question may still be there, so nothing but space comes before the answer.
#[cfg(windows)]
fn answer_as_docker(pipe: &Path, answers: serde_json::Value) {
    let place = " ".repeat(200);
    std::fs::write(pipe, format!("{place}\r\n\r\n{}", answers["/containers/json"])).unwrap();
}

/// Gives the checkout of the branch x back. See [`with_docker`].
fn rm_with_docker(lab: &Lab, answers: serde_json::Value, has_variable: bool) -> common::Said {
    with_docker(lab, &["rm", "x"], answers, has_variable)
}

/// Agentree where Docker answers on a socket. Which one, the variable `DOCKER_HOST` says, or else its command, as after
/// `docker context use`. That knows only one container, of a project that is called like the checkout, and writes all calls
/// to the file `bin/calls`.
fn with_docker(lab: &Lab, args: &[&str], answers: serde_json::Value, has_variable: bool) -> common::Said {
    let socket = tempfile::tempdir().unwrap();
    let socket = socket.path().join("docker.sock");
    answer_as_docker(&socket, answers);
    let address = format!("{}://{}", if cfg!(windows) { "npipe" } else { "unix" }, socket.display());
    let (variable, chosen) = if has_variable { (&*address, "ssh://me@server") } else { ("", &*address) };
    let bin = lab.root().join("bin");
    let known = "shop-1-db-1 com.docker.compose.project=shop-1";
    let unix = format!(
        "echo \"$*\" >> \"$(dirname \"$0\")/calls\"; case $1 in ps) echo {known} ;; *) echo '{chosen}' ;; esac"
    );
    let windows = format!(">>\"%~dp0calls\" echo %*& if \"%~1\"==\"ps\" (echo {known}) else echo {chosen}");
    common::write_program(&bin, "docker", &unix, &windows);
    let mut command = lab.command(AGENTREE, &lab.main);
    say(command.args(args).env("DOCKER_HOST", variable).env("PATH", path_with(&bin)))
}

/// How Docker names a directory. Docker Desktop tells where its virtual machine sees the files of Windows.
fn as_a_volume(dir: &Path) -> String {
    let path = dir.to_str().unwrap();
    path.split_once(":\\").map_or_else(
        || path.to_owned(),
        |(drive, path)| format!("/run/desktop/mnt/host/{}/{}", drive.to_lowercase(), path.replace('\\', "/")),
    )
}

#[test]
fn a_checkout_whose_files_a_container_uses_is_not_given_back() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("notes/a.txt", "")]);
    let container = |name: &str, sources: &[&Path]| {
        let mounts: Vec<_> = sources.iter().map(|dir| serde_json::json!({ "Source": as_a_volume(dir) })).collect();
        serde_json::json!({ "Names": [name], "Labels": { "com.docker.compose.project": "mine" }, "Mounts": mounts })
    };
    let web = container("/web", &[Path::new("/var/lib/docker/volumes/cache"), &top.join("notes")]);
    let answers = serde_json::json!({ "/containers/json": [container("/other", &[&lab.main]), web] });
    for has_variable in [true, false] {
        let said = rm_with_docker(&lab, answers.clone(), has_variable);
        assert!(said.code == 1 && said.err.contains("x is in use by the container web\n"), "{}", said.err);
    }
    change_slot(&lab, |slot| slot["compose"] = serde_json::json!(["mine"]));
    let said = rm_with_docker(&lab, answers, true);
    assert_eq!(said.code, 0, "containers of its own projects go with it: {}", said.err);
}

#[test]
fn rm_names_the_volumes_that_are_deleted_with_a_checkout() {
    let lab = shop();
    lab.checkout("x");
    change_slot(&lab, |slot| slot["compose"] = serde_json::json!(["shop-1-3fa9"]));
    let volume = |name: &str, project: &str| serde_json::json!({ "Name": name, "Labels": { "com.docker.compose.project": project } });
    // The second one has the same name in every checkout.
    let volumes = [("shop-1-3fa9_data", "shop-1-3fa9"), ("shop-data", "shop-1-3fa9"), ("shop_data", "shop")];
    let volumes = volumes.map(|(name, project)| volume(name, project));
    let answer =
        serde_json::json!({ "Volumes": [volumes[0], volumes[1], volumes[2], { "Name": "x", "Labels": null }] });
    // On Windows, all questions get the same answer.
    let said = rm_with_docker(&lab, serde_json::json!({ "/containers/json": answer, "/volumes": answer }), true).err;
    assert!(said.contains("  volume shop-1-3fa9_data is deleted with everything in it\n"), "{said}");
    assert_eq!(said.matches("is deleted").count(), 1, "{said}");
}

/// Gives the first checkout a Compose project. Returns what Docker answers if that has a volume.
fn with_a_volume(lab: &Lab) -> serde_json::Value {
    change_slot(lab, |slot| slot["compose"] = serde_json::json!(["shop-1-3fa9"]));
    let labels = serde_json::json!({ "com.docker.compose.project": "shop-1-3fa9" });
    let answer = serde_json::json!({ "Volumes": [{ "Name": "shop-1-3fa9_data", "Labels": labels }] });
    serde_json::json!({ "/containers/json": answer, "/volumes": answer })
}

#[test]
fn a_volume_is_named_that_is_deleted_with_the_checkout_of_an_earlier_commit() {
    let lab = shop();
    lab.agentree(&["new", "--detach", "main"]);
    lab.git(&["commit", "-q", "--allow-empty", "-m", "more"]);
    let said = with_docker(&lab, &["new", "--detach", "main"], with_a_volume(&lab), true).err;
    assert!(said.contains("ended with the earlier checkout of main: the volume shop-1-3fa9_data\n"), "{said}");
}

#[test]
fn a_volume_is_named_that_is_deleted_with_the_checkout_of_an_agent_that_is_gone() {
    let (lab, _) = abandoned();
    // Otherwise the background process of the next command gives it back, and that one cannot ask our Docker.
    change_slot(&lab, |slot| slot["looked_at"] = u32::MAX.into());
    lab.checkout("b");
    change_slot(&lab, |slot| slot["looked_at"] = 0.into());
    with_docker(&lab, &["tidy", lab.main.to_str().unwrap()], with_a_volume(&lab), true);
    let said = lab.agentree(&["new", "a"]).err;
    let note =
        "the volume shop-1-3fa9_data of an earlier checkout of a, in which somebody may have written, was deleted\n";
    assert!(said.contains(note), "{said}");
}

/// Waits until `agentree` has called Docker for this.
fn wait_for_call(lab: &Lab, call: &str) {
    let start = std::time::Instant::now();
    let calls = || std::fs::read_to_string(lab.root().join("bin/calls")).unwrap_or_default();
    while !calls().contains(call) {
        assert!(start.elapsed().as_secs() < 20, "no {call:?}: {}", calls());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// What Docker says about one container for each of these directories, in which somebody has started a Compose project.
fn started_in(project: &str, places: &[&Path]) -> serde_json::Value {
    let container = |place: &&Path| {
        let labels = serde_json::json!({
            "com.docker.compose.project": project,
            "com.docker.compose.project.working_dir": place,
        });
        serde_json::json!({ "Names": [format!("/{project}-db-1")], "Labels": labels, "Mounts": [] })
    };
    serde_json::json!({ "/containers/json": places.iter().map(container).collect::<Vec<_>>() })
}

/// As with `docker compose -p`.
#[test]
fn a_container_of_a_project_with_another_name_is_in_the_way_if_somebody_has_started_it_there() {
    let lab = shop();
    let top = lab.checkout("x");
    change_slot(&lab, |slot| slot["compose"] = serde_json::json!(["shop-1-1f3a"]));
    let said = rm_with_docker(&lab, started_in("mine", &[&top]), true);
    assert!(said.code == 1 && said.err.contains("x is in use by the container mine-db-1\n"), "{}", said.err);
    let said = rm_with_docker(&lab, started_in("mine", &[&lab.main]), true);
    assert_eq!(said.code, 0, "{}", said.err);
}

/// As with `docker compose -f`, which does not read our file.
#[test]
fn a_project_that_is_called_like_the_checkout_stays_if_it_may_belong_to_others() {
    let lab = shop();
    let top = lab.checkout("x");
    let change = |name: &str, value: serde_json::Value| change_slot(&lab, |slot| slot[name] = value);
    change("compose", serde_json::json!(["shop-1-1f3a"]));
    // Somebody has started it in a directory of this name elsewhere, too.
    let said = rm_with_docker(&lab, started_in("shop-1", &[&top.join("infra"), &lab.main]), true);
    assert!(said.code == 1 && said.err.contains("in use by the container shop-1-db-1"), "{}", said.err);
    change("adopted", true.into());
    let said = rm_with_docker(&lab, started_in("shop-1", &[&top]), true);
    assert!(said.code == 1 && said.err.contains("in use by the container shop-1-db-1"), "{}", said.err);
}

#[test]
fn a_project_that_is_called_like_the_checkout_goes_with_it_if_all_was_started_there() {
    for args in [&["rm", "x"][..], &["rm", "--purge", "x"]] {
        let lab = shop();
        let top = lab.checkout("x");
        change_slot(&lab, |slot| slot["compose"] = serde_json::json!(["shop-1-1f3a"]));
        let mut answers = started_in("shop-1", &[&top.join("infra"), &top]);
        let labels = serde_json::json!({ "com.docker.compose.project": "shop-1" });
        answers["/volumes"] = serde_json::json!({ "Volumes": [{ "Name": "shop-1_data", "Labels": labels }] });
        // If there is work, all stays, but the containers stop.
        write(&top, &[("a.txt", "an idea\n")]);
        let said = rm_with_docker(&lab, answers.clone(), true);
        assert!(said.err.contains("for 30 days"), "{}", said.err);
        wait_for_call(&lab, "stop shop-1-db-1");
        lab.checkout("x");
        write(&top, &[("a.txt", "a\n")]);
        let said = with_docker(&lab, args, answers, true);
        assert_eq!(said.code, 0, "{}", said.err);
        assert!(cfg!(windows) || said.err.contains("volume shop-1_data is deleted"), "{}", said.err);
        wait_for_call(&lab, "rm --force --volumes shop-1-db-1");
    }
}

/// Docker need not run when a checkout is given back.
#[test]
fn a_project_that_is_called_like_the_checkout_stays_if_somebody_may_have_started_it_since() {
    let lab = Lab::new(&[("a.txt", "a\n"), ("agentree.toml", "reuse-paths = true\n")]);
    let top = lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    lab.settle();
    change_slot(&lab, |slot| slot["leftovers"] = serde_json::json!(["shop-1-1f3a", "shop-1"]));
    let bin = lab.root().join("bin");
    common::write_program(&bin, "docker", "echo Cannot connect >&2; exit 1", "echo Cannot connect>&2& exit /b 1");
    let said = say(lab.command(AGENTREE, &top).arg("adopt").env("PATH", path_with(&bin)));
    assert_eq!(said.code, 0, "{}", said.err);
    lab.wait_for("cannot delete the containers of shop-1-1f3a: ");
}

/// As with `docker run -v ~/code:/code -w /code/shop-1`. Others get the whole disk to see how full it is.
#[test]
#[cfg(unix)]
fn a_container_that_has_more_than_the_checkout_counts_only_if_it_works_there() {
    let lab = shop();
    lab.checkout("x");
    let container = |id: &str| {
        let mounts = [serde_json::json!({ "Source": lab.root(), "Destination": "/code" })];
        serde_json::json!({ "Id": id, "Names": [format!("/{id}")], "Labels": {}, "Mounts": mounts })
    };
    let working_in = |place: &str| serde_json::json!({ "Config": { "WorkingDir": place } });
    let mut answers = serde_json::json!({
        "/containers/json": [container("monitor"), container("tests")],
        "/containers/monitor/json": working_in("/"),
        "/containers/tests/json": working_in("/code/shop-1"),
    });
    let said = rm_with_docker(&lab, answers.clone(), true);
    assert!(said.code == 1 && said.err.contains("x is in use by the container tests\n"), "{}", said.err);
    answers["/containers/tests/json"] = working_in("/code/shop");
    let said = rm_with_docker(&lab, answers, true);
    assert_eq!(said.code, 0, "{}", said.err);
}

/// As in a window of Git Bash, where the program that has started the shell is always gone.
#[cfg(windows)]
#[test]
fn a_shell_is_in_the_way_only_if_it_has_something_to_do() {
    // The last one works without other programs, as a script for PowerShell can.
    for (order, code) in [(&[][..], 0), (&["/e:on", "/k", "ver"], 0), (&["/c", "set /p line="], 1)] {
        let lab = shop();
        let mut starter = std::process::Command::new("cmd");
        starter.args(["/c", "start", "/b", "cmd"]).args(order).current_dir(lab.checkout("x"));
        let mut starter = starter.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let input = starter.stdin.take();
        starter.wait().unwrap();
        let said = lab.agentree_in(&lab.main, &["rm", "x"]);
        drop(input);
        assert_eq!(said.code, code, "{order:?}: {}", said.err);
    }
}

/// As with MSYS2, where `cmd` runs a script that starts the shell. On Unix, a command takes the place of agentree.
#[cfg(windows)]
#[test]
fn what_only_runs_a_shell_that_waits_is_in_the_way_only_if_it_gives_the_checkout_back_itself() {
    for (flag, code) in [(None, 0), (Some("--rm"), 1)] {
        let lab = shop();
        let mut command = lab.command(AGENTREE, &lab.main);
        let guest = Guest::of(command.args(["run", "x"]).args(flag).args(["--", "cmd", "/c", "cmd /k echo began"]));
        let said = lab.agentree_in(&lab.main, &["rm", "x"]);
        assert!(guest.leave(), "the shell was stopped");
        assert_eq!(said.code, code, "{flag:?}: {}", said.err);
    }
}

#[test]
fn a_program_that_does_not_exist_leaves_no_checkout_behind() {
    let lab = shop();
    assert!(refusal(&lab, &["run", "x", "--rm", "--", "no-such-program"]).contains("cannot run no-such-program"));
    assert_eq!(used(&lab), [""; 0]);
}

#[test]
#[cfg(unix)]
fn a_signal_reaches_the_command_and_its_checkout_is_given_back() {
    let lab = shop();
    let script = "trap 'exit 7' TERM; echo began; while :; do sleep 0.05; done";
    let mut command = lab.command(AGENTREE, &lab.main);
    command.args(["run", "x", "--rm", "--", "sh", "-c", script]).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut String::new()).unwrap();
    // SAFETY: a plain system call.
    unsafe { libc::kill(child.id().cast_signed(), libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().code(), Some(7));
    assert_eq!(used(&lab), [""; 0]);
}

// Places

#[test]
fn a_clone_in_the_old_place_of_a_repository_gets_other_ports() {
    let mut lab = shop();
    lab.checkout("a");
    let old = lab.main.clone();
    move_main(&mut lab, "store");
    lab.git(&["clone", "-q", ".", old.to_str().unwrap()]);
    lab.agentree_in(&old, &["new", "b"]);
    let ports = |main: &Path| -> serde_json::Value {
        let list: Vec<serde_json::Value> = serde_json::from_str(&lab.agentree_in(main, &["ls", "--json"]).out).unwrap();
        list[0]["ports"].clone()
    };
    assert_ne!(ports(&old), ports(&lab.main));
}

#[test]
fn a_copy_of_a_repository_does_not_know_the_checkouts_of_the_original() {
    let lab = shop();
    let top = lab.checkout("a");
    lab.settle();
    let copy = lab.root().join("copy");
    copy_dir(&lab.main, &copy);
    let said = lab.agentree_in(&copy, &["ls", "--json"]);
    assert_eq!(said.out.trim_end(), "[]", "{}", said.err);
    assert_eq!(lab.checkout("a"), top);
    lab.verify();
}

#[test]
fn the_list_shows_work_after_the_repository_was_moved() {
    let mut lab = shop();
    write(&lab.checkout("a"), &[("idea.txt", "")]);
    move_main(&mut lab, "store");
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("1 uncommitted file"), "{list}");
}

#[cfg(unix)]
#[test]
fn the_list_needs_no_permission_to_write() {
    use std::os::unix::fs::PermissionsExt;
    let lab = shop();
    write(&lab.checkout("a"), &[("idea.txt", "")]);
    lab.settle();
    let of_git = lab.main.join(".git/worktrees/shop-1");
    let set_mode = |mode| std::fs::set_permissions(&of_git, std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    let list = lab.agentree(&["ls"]).out;
    set_mode(0o755);
    assert!(list.contains("1 uncommitted file"), "{list}");
}

#[test]
fn a_checkout_that_cannot_be_examined_is_not_listed_as_clean() {
    let lab = shop();
    lab.checkout("a");
    std::fs::write(lab.main.join(".git/worktrees/shop-1/index"), "damaged").unwrap();
    let list = lab.agentree(&["ls"]).out;
    assert!(list.contains("cannot be read") && !list.contains("clean"), "{list}");
}

#[cfg(unix)]
#[test]
fn whoever_may_not_make_checkouts_in_a_directory_learns_how_to_choose_another_one() {
    use std::os::unix::fs::PermissionsExt;
    let lab = shop();
    let closed = lab.root().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let set_mode = |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    let is_root = std::fs::create_dir(closed.join("probe")).is_ok();
    let said = ["../closed", "../closed/trees"].map(|dir| {
        write(&lab.main, &[("agentree.toml", &format!("dir = \"{dir}\"\n"))]);
        lab.agentree_in(&lab.main, &["new", "x"]).err
    });
    set_mode(0o755);
    let is_helpful = |said: &String| said.contains("Permission denied") && said.contains("set dir in agentree.toml");
    assert!(is_root || said.iter().all(is_helpful), "{said:?}");
}

#[test]
fn a_checkout_that_git_has_moved_can_be_adopted() {
    let lab = shop();
    let moved = lab.root().join("elsewhere");
    lab.git(&["worktree", "move", lab.checkout("q").to_str().unwrap(), moved.to_str().unwrap()]);
    assert_eq!(lab.agentree_in(&moved, &["adopt"]).out.trim_end(), moved.to_str().unwrap());
    assert_eq!(lab.checkout("q"), moved);
}

#[test]
fn checkouts_can_be_inside_of_the_main_one() {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", "dir = \"trees\"\n"), ("node_modules/x/index.js", "")]);
    for (branch, name) in [("a", "shop-1"), ("b", "shop-2")] {
        let top = lab.checkout(branch);
        assert_eq!(top, lab.main.join("trees").join(name));
        assert!(top.join("node_modules/x/index.js").exists() && !top.join("trees").exists());
    }
}

/// Asks for a new branch in each of several directories, and in the last checkout that comes of that. All checkouts must
/// be next to each other in `root`.
fn verify_found_from(lab: &Lab, places: &[&Path], root: &Path) {
    let ask = |place: &Path, branch: &str| {
        let said = lab.agentree_in(place, &["new", branch]);
        assert_eq!(said.code, 0, "in {}: {}", place.display(), said.err);
        let top = PathBuf::from(said.out.trim_end());
        assert_eq!(top.parent(), Some(root), "asked in {}", place.display());
        top
    };
    let made: Vec<PathBuf> = places.iter().enumerate().map(|(at, place)| ask(place, &format!("b{at}"))).collect();
    ask(made.last().unwrap(), "from-a-checkout");
}

#[test]
fn a_repository_without_a_checkout_of_its_own_is_found_from_everywhere() {
    for name in [".bare", ".git"] {
        let origin = shop();
        let project = origin.root().join("project");
        origin.git(&["clone", "-q", "--bare", ".", project.join(name).to_str().unwrap()]);
        if name == ".bare" {
            write(&project, &[(".git", "gitdir: ./.bare\n")]);
        }
        origin.git_in(&project, &["worktree", "add", "-q", "main"]);
        verify_found_from(&origin, &[&project, &project.join(name), &project.join("main")], &project);
    }
}

#[test]
fn a_bare_repository_keeps_its_main_checkout_when_another_branch_is_checked_out_there() {
    let origin = Lab::new(&[(".gitignore", ".env\n")]);
    let project = origin.root().join("project");
    origin.git(&["clone", "-q", "--bare", ".", project.join("shop.git").to_str().unwrap()]);
    origin.git_in(&project.join("shop.git"), &["worktree", "add", "-q", "../main", "main"]);
    let main = project.join("main");
    write(&main, &[(".env", "OF=main\n")]);
    let new = |place: &Path, branch: &str| {
        let said = origin.agentree_in(place, &["new", branch]);
        assert_eq!(said.code, 0, "{}", said.err);
        PathBuf::from(said.out.trim_end())
    };
    let first = new(&main, "a");
    origin.git_in(&main, &["switch", "-q", "--detach"]);
    assert_eq!(read(new(&first, "b").join(".env")), "OF=main\n");
    // Somebody merges there.
    origin.git_in(&first, &["switch", "-q", "main"]);
    write(&first, &[(".env", "OF=a\n")]);
    assert_eq!(read(new(&main, "c").join(".env")), "OF=main\n");
    origin.git_in(&first, &["switch", "-q", "a"]);
    origin.git_in(&main, &["switch", "-q", "main"]);
    origin.git_in(&project, &["-C", "shop.git", "worktree", "move", main.to_str().unwrap(), "../moved"]);
    assert_eq!(read(new(&project.join("moved"), "d").join(".env")), "OF=main\n");
}

#[test]
fn a_repository_whose_git_directory_is_elsewhere_is_found_from_a_checkout() {
    let origin = shop();
    let (store, project) = (origin.root().join("store"), origin.root().join("project"));
    origin.git(&["clone", "-q", "--separate-git-dir", store.to_str().unwrap(), ".", project.to_str().unwrap()]);
    // Already the first checkout has something to hide from git: no branch has this rule.
    write(&project, &[(".gitignore", ".env.local\n"), (".env.local", "")]);
    verify_found_from(&origin, &[&project], origin.root());
}

#[test]
fn a_repository_that_is_a_submodule_is_found_from_a_checkout() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "")]);
    verify_found_from(&lab, &[&lab.main.join("lib")], lab.root());
    assert_eq!(lab.git(&["status", "--porcelain"]), "", "the project around it has new files");
}

/// Changes the format of references if necessary. Returns false if git does not know it.
fn uses(lab: &Lab, format: &str) -> bool {
    let migrate = ["refs", "migrate", &format!("--ref-format={format}")];
    format == "files" || say(lab.command("git", &lab.main).args(migrate)).code == 0
}

/// With the newer format of references, the file `HEAD` does not say which branch is checked out.
#[test]
fn branches_are_known_whatever_the_format_of_references() {
    let lab = shop();
    if !uses(&lab, "reftable") {
        return;
    }
    let top = lab.checkout("a");
    write(&top, &[("idea.txt", "")]);
    assert_eq!(lab.list()[0]["branch"], "a");
    lab.agentree(&["rm", "a"]);
    assert_eq!(lab.checkout("a"), top);
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "a");
}

#[test]
fn a_branch_with_commits_in_its_log_stays_whatever_the_format_of_references() {
    for format in ["files", "reftable"] {
        let lab = shop();
        if !uses(&lab, format) {
            return;
        }
        let top = lab.checkout("a");
        lab.agentree(&["rm", &lab.checkout("b").to_string_lossy()]);
        lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "taken back"]);
        lab.git_in(&top, &["reset", "-q", "--hard", "main"]);
        lab.agentree(&["rm", "a"]);
        assert_eq!(lab.git(&["branch", "--format=%(refname:short)"]), "a\nmain", "{format}");
    }
}

#[test]
fn a_worktree_that_is_no_longer_looked_after_gets_its_settings_back() {
    let lab = Lab::new(&[(".gitignore", ".env\n.envrc\n"), ("db/compose.yaml", "services: {}\n")]);
    let for_direnv = "export COMPOSE_PROJECT_NAME=\"shop-$USER\"\nexport PORT=3000\n";
    write(&lab.main, &[(".env", "PORT=3000\nAPI_URL=http://localhost:3000/api\n"), (".envrc", for_direnv)]);
    let tree = lab.root().join("tree");
    lab.git(&["worktree", "add", "-q", tree.to_str().unwrap()]);
    for args in [&["rm", "tree"][..], &["rm", "--purge", "tree"]] {
        lab.agentree(&["adopt", tree.to_str().unwrap()]);
        assert_ne!(read(tree.join(".env")), read(lab.main.join(".env")));
        assert!(read(tree.join("db/.env")).contains("COMPOSE_PROJECT_NAME="));
        assert!(read(tree.join(".envrc")).contains("COMPOSE_PROJECT_NAME=tree-"));
        let said = lab.agentree(args);
        assert!(said.err.contains("no longer prepared by agentree; the directory stays"), "{}", said.err);
        for name in [".env", ".envrc"] {
            assert_eq!(read(tree.join(name)), read(lab.main.join(name)), "{}", said.err);
        }
        assert_eq!(names_in(&tree.join("db")), ["compose.yaml"]);
    }
}

// Locks

/// Makes the lock files of a git that works in the only checkout. Returns their directory.
fn lock(lab: &Lab) -> PathBuf {
    let entries = lab.main.join(".git/worktrees");
    let entry = entries.join(&names_in(&entries)[0]);
    write(&entry, &[("HEAD.lock", ""), ("index.lock", ""), ("reftable/tables.list.lock", "")]);
    entry
}

#[test]
fn a_git_that_was_killed_is_in_the_way_of_no_other_branch() {
    for format in ["files", "reftable"] {
        let lab = shop();
        if !uses(&lab, format) {
            return;
        }
        lab.checkout("a");
        lock(&lab);
        lab.agentree(&["rm", "a"]);
        lab.settle();
        lock(&lab);
        let top = lab.checkout("b");
        assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "b");
        assert_eq!(lab.slots().len(), 1, "the checkout was not used again");
    }
}

#[test]
fn a_git_that_was_killed_does_not_keep_work_from_its_branch() {
    let lab = shop();
    let top = lab.checkout("a");
    write(&top, &[("idea.txt", "")]);
    lock(&lab);
    lab.agentree(&["rm", "a"]);
    lock(&lab);
    assert_eq!(lab.checkout("a"), top);
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "a");
}

#[test]
fn a_git_that_was_killed_is_not_in_the_way_of_a_shell_that_stands_in_its_checkout() {
    let lab = shop();
    let top = lab.checkout("a");
    lock(&lab);
    let program = std::path::absolute(AGENTREE).unwrap();
    // Without a second command, a shell would let ours take its place.
    let words = line("agentree rm a; true", "agentree rm a& echo.");
    let mut command = lab.command(words[0], &top);
    let said = say(command.args(&words[1..]).env("PATH", path_with(program.parent().unwrap())));
    assert!(said.err.contains("a: given back"), "{}", said.err);
}

#[test]
fn a_git_that_waits_for_the_message_of_a_commit_keeps_its_lock() {
    let lab = shop();
    let top = lab.checkout("x");
    write(&top, &[("a.txt", "b\n")]);
    lab.agentree(&["rm", "x"]);
    let editor = "core.editor=echo began; read line; :";
    let guest = Guest::of(lab.command("git", &top).args(["-c", editor, "commit", "-q", "-a", "-m", "b", "--edit"]));
    assert_eq!(lab.checkout("x"), top);
    assert!(guest.leave(), "the commit has failed");
}

#[test]
fn a_git_in_another_container_keeps_its_lock() {
    let lab = shop();
    lab.checkout("x");
    use_elsewhere(&lab);
    let entry = lock(&lab);
    std::fs::remove_file(entry.join("HEAD.lock")).unwrap();
    lab.agentree(&["rm", "--force", "x"]);
    assert!(entry.join("index.lock").exists());
}

// Checkouts that nobody has given back

/// A checkout made by an agent that is gone, when there are more than allowed.
fn abandoned() -> (Lab, PathBuf) {
    let lab = shop();
    write(&lab.main, &[("agentree.toml", "slots = 1\n")]);
    let top = lab.checkout("a");
    let holder = serde_json::json!({ "pid": u32::MAX, "started": 1, "name": "claude" });
    change_slot(&lab, |slot| slot["lease"]["holder"] = holder);
    (lab, top)
}

/// Changes what agentree has written down about the first checkout.
fn change_slot(lab: &Lab, change: impl FnOnce(&mut serde_json::Value)) {
    let file = lab.main.join(".git/agentree/slots/shop-1.json");
    let mut slot = serde_json::from_str(&read(&file)).unwrap();
    change(&mut slot);
    std::fs::write(file, slot.to_string()).unwrap();
}

/// Makes it look as if the first checkout was used in a container that has the number of this machine, but was started at
/// another time, as `systemd-nspawn` runs a copy of the machine.
fn use_elsewhere(lab: &Lab) {
    change_slot(lab, |slot| {
        let place = &mut slot["lease"]["places"][0];
        let machine = format!("{} copy 7", place["machine"].as_str().unwrap());
        *place = serde_json::json!({ "machine": machine, "boot": "1", "space": "pid:[4026532456]" });
    });
}

/// Lets the background process do its work. The one that agentree has started may be at it already, and then ours ends
/// at once.
fn tidy(lab: &Lab) {
    let wait = || std::fs::File::create(lab.main.join(".git/agentree/cleaning.lock")).unwrap().lock().unwrap();
    wait();
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    wait();
}

#[test]
fn the_checkout_of_an_agent_that_is_gone_goes_to_the_next_one() {
    let (lab, _) = abandoned();
    lab.checkout("b");
    tidy(&lab);
    assert_eq!(used(&lab), ["b"]);
}

#[test]
fn a_checkout_with_the_work_of_an_agent_that_is_gone_is_looked_at_again_after_a_while() {
    let (lab, top) = abandoned();
    write(&top, &[("idea.txt", "")]);
    lab.checkout("b");
    tidy(&lab);
    std::fs::remove_file(top.join("idea.txt")).unwrap();
    tidy(&lab);
    assert_eq!(used(&lab), ["a", "b"], "looking for work takes long, so it is not done at every command");
    change_slot(&lab, |slot| slot["looked_at"] = 1.into());
    tidy(&lab);
    assert_eq!(used(&lab), ["b"]);
}

#[test]
fn a_checkout_in_which_somebody_stands_is_not_taken_away() {
    let (lab, top) = abandoned();
    let mut command = lab.command(line("", "")[0], &top);
    command.args(&line("read line", "set /p line=")[1..]).stdin(Stdio::piped()).stdout(Stdio::null());
    let mut visitor = command.spawn().unwrap();
    lab.checkout("b");
    tidy(&lab);
    let used = used(&lab);
    drop(visitor.stdin.take());
    visitor.wait().unwrap();
    assert_eq!(used, ["a", "b"]);
}

#[test]
fn a_checkout_that_was_used_in_another_container_is_not_taken_away() {
    let (lab, _) = abandoned();
    use_elsewhere(&lab);
    lab.checkout("b");
    tidy(&lab);
    let said = refusal(&lab, &["rm", "a"]) + &refusal(&lab, &["rm", "--purge", "a"]);
    assert_eq!(said.matches("another container").count(), 2, "{said}");
    assert_eq!(used(&lab), ["a", "b"]);
    lab.agentree(&["rm", "--purge", "--force", "a"]);
    assert_eq!(used(&lab), ["b"]);
}

#[test]
fn a_checkout_that_was_used_in_another_container_and_cannot_be_seen_is_deleted_only_by_force() {
    let lab = shop();
    let top = lab.checkout("a");
    use_elsewhere(&lab);
    // This is how somebody tells git that a worktree is not always there.
    lab.git(&["worktree", "lock", top.to_str().unwrap()]);
    write(lab.root(), &[("far/notes.txt", "")]);
    rename(&top, &lab.root().join("far/away"));
    for args in [&["rm", "a"][..], &["rm", "--purge", "a"]] {
        let said = refusal(&lab, args);
        assert!(said.contains("agentree rm --purge --force "), "{args:?}: {said}");
    }
    lab.agentree(&["rm", "--purge", "--force", "a"]);
    assert_eq!(used(&lab), [""; 0]);
}

#[test]
fn a_checkout_that_was_used_in_another_container_is_forgotten_only_by_force() {
    let lab = shop();
    let top = lab.checkout("a");
    use_elsewhere(&lab);
    write(&top, &[("new.txt", "")]);
    lab.git_in(&top, &["add", "."]);
    // As in a container where something else is mounted in its place.
    let away = lab.root().join("far/away");
    write(lab.root(), &[("far/notes.txt", "")]);
    rename(&top, &away);
    let said = refusal(&lab, &["rm", "a"]) + &refusal(&lab, &["rm", "--purge", "a"]);
    assert_eq!(said.matches("another container").count(), 2, "{said}");
    rename(&away, &top);
    assert_eq!(lab.git_in(&top, &["status", "--short"]), "A  new.txt");
    rename(&top, &away);
    lab.agentree(&["rm", "--force", "a"]);
    assert_eq!(used(&lab), [""; 0]);
}

#[test]
fn places_from_before_a_new_start_of_the_machine_are_forgotten() {
    let lab = shop();
    lab.checkout("a");
    let places = || lab.slots()[0]["lease"]["places"].clone();
    let here = places();
    change_slot(&lab, |slot| slot["lease"]["places"][0]["boot"] = "an earlier one".into());
    lab.checkout("a");
    assert_eq!(places(), here);
}

#[test]
fn a_preparation_in_another_container_is_not_disturbed() {
    let lab = shop();
    let top = lab.checkout("a");
    use_elsewhere(&lab);
    change_slot(&lab, |slot| slot["phase"] = "changing".into());
    lab.checkout("b");
    assert!(top.exists(), "nobody can see from here whether it goes on");
    change_slot(&lab, |slot| slot["lease"]["since"] = 1.into());
    lab.checkout("c");
    assert!(!top.exists(), "no preparation takes that long");
}

#[test]
fn a_visitor_does_not_take_the_place_of_an_agent_in_another_container() {
    let (lab, _) = abandoned();
    use_elsewhere(&lab);
    lab.checkout("a");
    assert_eq!(lab.slots()[0]["lease"]["holder"]["pid"], u32::MAX);
}

#[test]
#[cfg(unix)]
fn a_directory_that_cannot_be_read_counts_as_work() {
    use std::os::unix::fs::PermissionsExt;
    let lab = shop();
    let closed = lab.checkout("x").join("customer-data");
    write(&closed, &[("list.csv", "")]);
    let set_mode = |mode| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o000);
    let is_root = std::fs::read_dir(&closed).is_ok();
    let said = lab.agentree(&["rm", "x"]);
    set_mode(0o755);
    assert!(is_root || said.err.contains("customer-data"), "{}", said.err);
}

// What cannot be deleted

/// Changes who may delete a directory and what is in it. On Linux, a container that runs as root makes such directories. On
/// macOS, anybody can.
#[cfg(target_os = "macos")]
fn set_rule(lab: &Lab, dir: &Path, rule: &[&str]) {
    assert_eq!(say(lab.command("chmod", dir).args(rule).arg(".")).code, 0);
}

#[test]
#[cfg(target_os = "macos")]
fn what_nobody_may_delete_is_listed_and_in_the_way_of_nothing_else() {
    let lab = Lab::new(&[(".gitignore", "dist\n"), ("package.json", "{}")]);
    let [a, b] = ["a", "b"].map(|branch| lab.checkout(branch));
    write(&a, &[("dist/a.js", ""), ("dist/more/a.js", "")]);
    write(&b, &[("dist/a.js", ""), ("dist/more/a.js", "")]);
    // The first one cannot be taken out of its checkout. The second one can.
    let locked = [a.join("dist"), b.join("dist/more")];
    locked.iter().for_each(|dir| set_rule(&lab, dir, &["+a", "everyone deny delete,delete_child"]));
    lab.agentree(&["rm", "a", "b"]);
    lab.settle();
    let left = lab.main.join(".git/agentree/undeletable");
    let (names, list) = (names_in(&left), lab.agentree(&["ls"]).out);
    set_rule(&lab, &left, &["-R", "-N"]);
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(list.contains(&format!("sudo rm -r {}\n", left.display())), "{list}");
    assert!(list.contains("1 unused checkout waits"), "{list}");
}

/// Somebody has made a branch in the submodule, so the next branch gets a new one.
#[test]
#[cfg(target_os = "macos")]
fn what_nobody_may_delete_in_a_submodule_is_not_in_the_way_of_the_next_branch() {
    for settings in ["", "reuse-paths = true\n"] {
        let (_library, lab) = Lab::with_submodule(&[("code/lib.txt", "1\n")]);
        write(&lab.main, &[("agentree.toml", settings)]);
        lab.commit("settings");
        let lib = lab.checkout("x").join("lib");
        lab.git_in(&lib, &["branch", "fix"]);
        set_rule(&lab, &lib.join("code"), &["+a", "everyone deny delete,delete_child"]);
        lab.agentree(&["rm", "x"]);
        lab.settle();
        let list = lab.agentree(&["ls"]).out;
        let next = lab.checkout("y").join("lib");
        let branches = lab.git_in(&next, &["branch", "--list", "fix"]);
        set_rule(&lab, lab.root(), &["-R", "-N"]);
        assert!(list.contains("1 unused checkout waits"), "{settings:?}: {list}");
        assert_eq!((read(next.join("code/lib.txt")), branches), ("1\n".into(), String::new()), "{settings:?}");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn a_released_checkout_with_files_that_nobody_may_move_is_kept() {
    let lab = Lab::new(&[(".gitignore", "data\n")]);
    let top = lab.checkout("x");
    let busy = std::fs::File::create(lab.main.join(".git/agentree/cleaning.lock")).unwrap();
    busy.lock().unwrap();
    lab.agentree(&["rm", "x"]);
    write(&top, &[("data/labels.csv", "")]);
    set_rule(&lab, &top.join("data"), &["+a", "everyone deny delete,delete_child"]);
    // To close it is not enough: what other tests start at the same time has it open for a moment.
    let _ = busy.unlock();
    tidy(&lab);
    set_rule(&lab, &top.join("data"), &["-N"]);
    assert!(top.join("data/labels.csv").exists());
    assert_eq!(lab.slots()[0]["phase"], "kept", "{:#?}", lab.slots());
}
