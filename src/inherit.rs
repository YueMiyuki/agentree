//! Variables for programs in a checkout, and for shells there.
//!
//! They inherit ours, and some of these lead to another checkout: because somebody has activated a virtual environment
//! there, because the shell has loaded its settings, or because we have set them for that checkout. Programs prefer
//! variables to what they find in files, so they would work on its code and its databases. What becomes of a variable:
//!
//! 1. What we have set or changed is as it was before. In the main checkout, `agentree env` does nothing else.
//! 2. What tells where a program is, or git, direnv, Compose or Cargo where to work, is that of this checkout.
//! 3. A path, a port or a database of another checkout becomes the one that this checkout has instead.
//! 4. What still leads to a server or a database that only others have or had is left out, and `agentree run` names it.
//!    So is an address that git has brought into a file here since the checkout was prepared.
//! 5. What comes from an environment file of the main checkout stays if that file says the same here, or if it says
//!    nothing about it here and 3 has changed it. Otherwise it is left out.
//! 6. All others stay: they are the choice of the user.
//! 7. What is missing is added if a file that git does not ignore sets it and 3 changes it there; notes name exceptions.
//! 8. The `PORT` of the only server, those that begin with `AGENTREE_`, and those in `[env]` are always ours.
//!
//! What is left out, programs find in their files.

use crate::dotenv::{self, Changes, Variables};
use crate::git::{self, Repo};
use crate::needles::Needles;
use crate::state::{Slot, Store};
use crate::{cargo, compose, env, shell, submodules};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Variables that say where a process is and must not be rewritten, in addition to those of git.
const PLACES: [&str; 3] = ["PWD", "OLDPWD", "INIT_CWD"];

/// Every shell has these, so they do not tell whether it has loaded a file that sets them, too.
const OF_LOGIN: [&str; 5] = ["HOME", "LOGNAME", "PATH", "SHELL", "USER"];

/// By these, direnv knows which file it has loaded and what the variables were before. It puts them back when the shell
/// leaves the directory, also those that we have corrected.
const DIRENV: [&str; 4] = ["DIRENV_DIFF", "DIRENV_DIR", "DIRENV_FILE", "DIRENV_WATCHES"];

/// With these, Compose does not read `.env`, in which we have written where it finds the project.
const WITHOUT_ENV: [&str; 2] = ["COMPOSE_DISABLE_ENV_FILE", "COMPOSE_ENV_FILES"];

/// The variable that tells what we have changed in the others. It is encoded, because whoever looks for the name of a
/// setting must not find a value that does not count.
const RECORD: &str = "AGENTREE_DIFF";

/// Linux starts no program that has a longer variable, and Windows does not have any.
const LONGEST: usize = if cfg!(windows) { 32_000 } else { 130_000 };

/// The variables that two sets do not have in common, with the values in both.
type Differences = BTreeMap<String, (Option<String>, Option<String>)>;

/// What environment files say, by their paths.
type Settings = BTreeMap<PathBuf, Variables>;

/// Prepares a program for work in the checkout `own`, or in the main one if that is `None`. Its working directory must be
/// set already. Returns the names of variables that only we get, because they lead to a server or a database that this
/// checkout does not have, and it has nothing else for them.
pub fn adapt(command: &mut Command, repo: &Repo, store: &Store, own: Option<&Slot>) -> BTreeSet<String> {
    git::forget_repository(command);
    // Whoever gives out a checkout prepares it for what is unplanned.
    let (changes, left_out) = changes(&given(), repo, store, own, &BTreeSet::new());
    for (name, (_, value)) in changes {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    if let Some(dir) = command.get_current_dir().map(|dir| dir.components().collect::<PathBuf>()) {
        // Many programs read this instead of asking the system. Only shells set it by themselves.
        command.env("PWD", &dir).env_remove("OLDPWD");
        if std::env::var_os("INIT_CWD").is_some() {
            command.env("INIT_CWD", dir);
        }
    }
    left_out
}

/// What has to change in the variables of a shell. `found` is the checkout that it is in, if there is one. A variable
/// without a value has to go. People read this, too, so it has all variables of the checkout, also those that the shell has
/// already. Also returns the names of those that are [`unplanned`].
pub fn changes_in(found: Option<(Store, Slot)>) -> (BTreeMap<String, Option<String>>, BTreeSet<String>) {
    let given = given();
    let for_checkout = |(store, own): (Store, Slot)| {
        // Every command of an agent waits for us, and `Repo::find` runs git if the repository is bare.
        let main = own.variables.get(shell::MAIN)?.into();
        let common = store.dir.parent()?.to_path_buf();
        let repo = Repo { main, common, here: own.path.clone(), runs_code: |_| false };
        let mut unplanned = unplanned(&repo, &own);
        let (mut all, _) = changes(&given, &repo, &store, Some(&own), &unplanned);
        for name in variables_of(&own).into_keys() {
            all.entry(name).or_insert_with_key(|name| (None, given.get(name).cloned()));
        }
        unplanned.retain(|name| !own.variables.contains_key(name));
        Some((all, unplanned))
    };
    // Whoever names a file or a database of a checkout elsewhere means it.
    let elsewhere = || (differences(&given, &before(&given)), BTreeSet::new());
    let (changes, unplanned) = found.and_then(for_checkout).unwrap_or_else(elsewhere);
    (changes.into_iter().map(|(name, (_, value))| (name, value)).collect(), unplanned)
}

/// How the variables in `given` have to change for a program in the checkout `own`, or in the main one if that is `None`.
/// See [`adapt`] about the names, and [`unplanned`].
fn changes(
    given: &Variables,
    repo: &Repo,
    store: &Store,
    own: Option<&Slot>,
    unplanned: &BTreeSet<String>,
) -> (Differences, BTreeSet<String>) {
    let slots = store.all();
    let (wanted, left_out) = wanted(given, &slots, &places(repo, &slots), &repo.main, own, unplanned);
    (differences(given, &wanted), left_out)
}

/// The variables of this process, except for those that say where it is.
fn given() -> Variables {
    let text = |(name, value): (OsString, OsString)| Some((name.into_string().ok()?, value.into_string().ok()?));
    let is_place = |name: &str| PLACES.iter().chain(&git::LOCAL_VARIABLES).any(|place| name == *place);
    std::env::vars_os().filter_map(text).filter(|(name, _)| !is_place(name)).collect()
}

fn differences(from: &Variables, to: &Variables) -> Differences {
    let names: BTreeSet<&String> = from.keys().chain(to.keys()).collect();
    let differing = names.into_iter().filter(|name| from.get(*name) != to.get(*name));
    differing.map(|name| (name.clone(), (from.get(name).cloned(), to.get(name).cloned()))).collect()
}

/// Where the checkouts of a repository are, including the main one and those that we have not made.
pub fn places(repo: &Repo, slots: &[Slot]) -> Vec<PathBuf> {
    let ours = slots.iter().map(|slot| slot.path.clone());
    let places: BTreeSet<PathBuf> = ours.chain(repo.checkouts()).chain([repo.here.clone()]).collect();
    places.into_iter().collect()
}

/// The variables of a shell as they were before we changed them. What somebody has set since then stays.
fn before(given: &Variables) -> Variables {
    let mut found = given.clone();
    let record = found.remove(RECORD).and_then(|text| BASE64_STANDARD.decode(text).ok());
    let record: Differences = record.and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default();
    for (name, (old, ours)) in record {
        let value = match (found.remove(&name), old, ours) {
            (now, old, ours) if now == ours => old,
            (Some(now), Some(old), Some(ours)) => Some(without_ours(&now, &ours, &old)),
            (now, ..) => now,
        };
        found.extend(value.map(|value| (name, value)));
    }
    found
}

/// A list such as `PATH` to which somebody has added something. Directories that we have replaced in it are again those from
/// before.
fn without_ours(now: &str, ours: &str, old: &str) -> String {
    const SEPARATOR: &str = if cfg!(windows) { ";" } else { ":" };
    let pairs = ours.split(SEPARATOR).zip(old.split(SEPARATOR));
    // In an address, a colon stands before the host.
    let is_dir = |part: &str| Path::new(part).is_absolute() && !part.starts_with("//");
    let replaced: BTreeMap<&str, &str> = pairs.filter(|(dir, _)| is_dir(dir)).collect();
    let parts: Vec<&str> = now.split(SEPARATOR).map(|part| replaced.get(part).copied().unwrap_or(part)).collect();
    parts.join(SEPARATOR)
}

/// The variables that a program gets if the shell has those in `given`, together with our record. See [`changes`].
fn wanted(
    given: &Variables,
    slots: &[Slot],
    places: &[PathBuf],
    main: &Path,
    own: Option<&Slot>,
    unplanned: &BTreeSet<String>,
) -> (Variables, BTreeSet<String>) {
    let before = before(given);
    let (mut wanted, left_out) = translated(&before, slots, places, main, own, unplanned);
    let record = differences(&before, &wanted);
    let text = serde_json::to_vec(&record).map(|text| BASE64_STANDARD.encode(text)).unwrap_or_default();
    if !record.is_empty() && text.len() < LONGEST {
        wanted.insert(RECORD.to_owned(), text);
    }
    (wanted, left_out)
}

/// The variables that mean the same in the checkout `own`, or in the main one, as those in `given` do where they come from.
fn translated(
    given: &Variables,
    slots: &[Slot],
    places: &[PathBuf],
    main: &Path,
    own: Option<&Slot>,
    unplanned: &BTreeSet<String>,
) -> (Variables, BTreeSet<String>) {
    let needles = Needles::from_all(places, own.map_or(main, |own| &own.path));
    let is_project = |name: &String| slots.iter().any(|slot| slot.compose.contains(name));
    let leads_compose = own.is_some() || given.get(compose::NAME).is_some_and(is_project);
    // Without its variables, direnv would load a file of this checkout again, and our corrections would be lost.
    let is_loaded_elsewhere = given.get("DIRENV_DIR").and_then(|dir| needles.redirect(dir)).is_some();
    let is_wanted = |name: &str| match name {
        // Compose prefers these to the files that we write for it.
        compose::NAME | compose::FILES | compose::SEPARATOR => !leads_compose,
        _ => !is_loaded_elsewhere || !DIRENV.contains(&name),
    };
    let in_place = |value: &String| needles.redirect(value).unwrap_or_else(|| value.clone());
    let found = given.iter().filter(|(name, _)| is_wanted(name));
    let found = found.map(|(name, value)| (name.clone(), in_place(value))).collect();
    // By way of the main checkout, because we know how each of the others differs from it. What a checkout had before may
    // belong to this one now.
    let mut undo = Changes::default();
    slots.iter().chain(own).for_each(|slot| undo.add(slot.changes.reversed()));
    let found = dotenv::rewritten(&found, &undo);
    let Some(own) = own else { return (found, BTreeSet::new()) };
    let mut found = dotenv::rewritten(&found, &own.changes);
    let mut left_out = leave_out(&mut found, given, slots, main, own, unplanned);
    if given.keys().any(|name| WITHOUT_ENV.contains(&&**name)) {
        found.extend(own.compose_variables.clone());
    }
    if let Some(dir) = own.cargo.as_ref().map(|dir| own.path.join(dir).to_string_lossy().into_owned()) {
        let names: Vec<&str> = cargo::leading_out(&found, &own.path).collect();
        found.extend(names.into_iter().map(|name| (name.to_owned(), dir.clone())));
    }
    let mut all = variables_of(own);
    all.extend(found);
    all.extend(own.variables.clone());
    left_out.retain(|name| !all.contains_key(name));
    (all, left_out)
}

/// Takes out of `found` what leads to a server or a database that only others have, and what comes from an environment file
/// of the main checkout and does not count here. `given` are the same variables before they were translated. Returns the
/// names of the former, unless the file sets them here, too.
fn leave_out(
    found: &mut Variables,
    given: &Variables,
    slots: &[Slot],
    main: &Path,
    own: &Slot,
    unplanned: &BTreeSet<String>,
) -> BTreeSet<String> {
    let (mut of_main, of_own) = (settings_below(main, own), settings_below(&own.path, own));
    of_main.values_mut().for_each(|file| file.retain(|name, _| !OF_LOGIN.contains(&&**name)));
    let (mut there, mut here) = (Changes::default(), Changes::default());
    slots.iter().flat_map(|slot| [&slot.changes, &slot.former]).for_each(|changes| there.add(changes.clone()));
    of_main.values().for_each(|file| there.add(Changes::of_all(file)));
    for mut file in of_own.values().cloned() {
        file.retain(|name, _| !unplanned.contains(name));
        here.add(Changes::of_all(&file));
    }
    let [there, here] = [there, here].map(|all| dotenv::rewritten(found, &all));

    let loaded = loaded(&of_main, given);
    let mut left_out = BTreeSet::new();
    found.retain(|name, value| {
        let old = &given[name];
        let sources = loaded.iter().filter(|(_, file)| file.get(name) == Some(old));
        let own = sources.map(|(path, _)| of_own.get(*path).and_then(|file| file.get(name)));
        let own: Vec<Option<&String>> = own.collect();
        if there[name] != *value && here[name] == *value {
            left_out.extend(own.iter().all(Option::is_none).then(|| name.clone()));
            return false;
        }
        // Nobody knows which of several files counts. If none says anything, a program may fall back to a database that it
        // knows by itself, and that would be the one of the main checkout.
        own.iter().all(|own| own.map_or(value != old, |own| own == value || own == old))
    });
    left_out
}

/// The files of the main checkout that a shell has loaded. Then it has most of their values, and not only one that somebody
/// has chosen as well.
fn loaded<'a>(files: &'a Settings, shell: &Variables) -> Vec<(&'a PathBuf, &'a Variables)> {
    // Another one can replace some of them, such as `.env.local`.
    let is_said = |name: &String| {
        let value = shell.get(name);
        value.is_some() && files.values().any(|file| file.get(name) == value)
    };
    let is_loaded = |(_, file): &(&PathBuf, &Variables)| {
        let (same, others): (Vec<_>, Vec<_>) = file.iter().partition(|(name, _)| is_said(name));
        // The rest is the output of commands, or refers to something else.
        same.len() > others.iter().filter(|(_, value)| !dotenv::is_incomplete(value)).count()
    };
    files.iter().filter(is_loaded).collect()
}

/// The environment files below `top`, as far as they are in directories where `own` or the main checkout had some when it was
/// prepared.
fn settings_below(top: &Path, own: &Slot) -> Settings {
    let dirs = own.env_files.keys().filter_map(|path| path.parent());
    let mut found = Settings::new();
    for dir in dirs.chain([Path::new("")]).collect::<BTreeSet<_>>() {
        let names = std::fs::read_dir(top.join(dir)).into_iter().flatten().flatten().map(|entry| entry.file_name());
        for path in names.filter(|name| name.to_str().is_some_and(dotenv::is_env_file)).map(|name| dir.join(name)) {
            if let Some(text) = env::read(&top.join(&path)) {
                found.insert(path, dotenv::variables(&text));
            }
        }
    }
    found
}

/// The variables in tracked environment files of a checkout that lead to a server or a database for which it was not
/// prepared. Git has brought them since then, for example with a merge, so they may lead to those of the main checkout.
/// What git does not track is the work of somebody who is here.
pub fn unplanned(repo: &Repo, own: &Slot) -> BTreeSet<String> {
    let Ok(index) = submodules::files_of(repo, &own.path) else { return BTreeSet::new() };
    let mut found = BTreeSet::new();
    // JSON can only hold Unicode, so all others would always be new.
    for path in env::named(&index, dotenv::is_env_file).into_iter().filter(|path| path.to_str().is_some()) {
        let text = env::read(&own.path.join(&path)).unwrap_or_default();
        let (known, passed_on) = (own.env_files.get(&path), own.tracked.get(&path));
        let leading = dotenv::leading(&text, &own.changes);
        let replaced = dotenv::changed(&text, &dotenv::rewrite(&text, &own.changes));
        let mut new = dotenv::as_written(&text);
        new.retain(|name, value| {
            let before = known.and_then(|known| known.get(name));
            let is_new = before.map_or_else(|| leading.contains_key(name), |before| before != value);
            is_new && !(replaced.contains_key(name) && passed_on.is_some_and(|names| names.contains(name)))
        });
        found.extend(dotenv::with_dependents(&text, &dotenv::variables(&text), new.into_keys().collect()));
    }
    found
}

/// The variables that a checkout has for programs. Some take the place of values in files that git does not ignore. We
/// read these files each time, because whoever works in the checkout may have edited them.
pub fn variables_of(slot: &Slot) -> Variables {
    let mut found = BTreeMap::new();
    // If several files set a variable, the first one counts: `.env` comes before `.env.test`.
    for (path, names) in slot.tracked.iter().rev() {
        let before = env::read(&slot.path.join(path)).unwrap_or_default();
        let text = dotenv::rewrite(&before, &slot.changes);
        let replaced = dotenv::changed(&before, &text);
        for (name, value) in dotenv::variables(&text).into_iter().filter(|(name, _)| names.contains(name)) {
            // Programs do not resolve references in variables that they inherit.
            let is_ours = replaced.contains_key(&name) && !dotenv::is_incomplete(&value);
            found.insert(name, is_ours.then_some(value));
        }
    }
    let found = found.into_iter().filter_map(|(name, value)| Some((name, value?)));
    found.chain(slot.variables.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::run;
    use crate::git::testing::{repo, write};
    use crate::state::testing::slot;
    use tempfile::TempDir;

    const MAIN: &str = "/src/shop";

    /// A checkout with a port and a database of its own.
    fn checkout(id: &str, port: u16) -> Slot {
        let changes = Changes {
            ports: [(4000, port)].into(),
            databases: [((5432, "shop".into()), format!("shop_{port}"))].into(),
            ..Changes::default()
        };
        let variables = [("AGENTREE_PORT", port.to_string()), ("PORT", port.to_string())];
        let variables = variables.map(|(name, value)| (name.to_owned(), value)).into();
        Slot { changes, variables, compose: vec![format!("{id}-1f3a")], ..slot(id) }
    }

    fn variables(pairs: &[(&str, &str)]) -> Variables {
        pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    /// The variables of a program that is started in the checkout `own`, with our record.
    fn started(given: &Variables, slots: &[Slot], main: &Path, own: Option<&Slot>) -> Variables {
        let places: Vec<PathBuf> = slots.iter().map(|slot| slot.path.clone()).chain([main.into()]).collect();
        wanted(given, slots, &places, main, own, &BTreeSet::new()).0
    }

    /// The same without our record, if there are no files.
    fn after(given: &[(&str, &str)], slots: &[Slot], own: Option<&Slot>) -> Variables {
        let mut found = started(&variables(given), slots, Path::new(MAIN), own);
        found.remove(RECORD);
        found
    }

    /// A directory with the main checkout and one of ours, which have these environment files.
    fn with_files(in_main: &[(&str, &str)], in_own: &[(&str, &str)]) -> (TempDir, Slot) {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("shop"), in_main);
        write(&dir.path().join("shop-1"), in_own);
        let env_files = in_own.iter().map(|(path, _)| (path.into(), Variables::new())).collect();
        let own = Slot { path: dir.path().join("shop-1"), env_files, ..checkout("shop-1", 20_010) };
        (dir, own)
    }

    #[test]
    fn what_leads_to_another_checkout_leads_to_the_own_one_instead() {
        let slots = [checkout("shop-1", 20_010), checkout("shop-2", 20_020)];
        let given = |top: &str, port: &str, database: &str| {
            [
                ("API_PORT", port.to_owned()),
                ("APP_URL", format!("http://localhost:{port}/v1")),
                ("DATABASE_URL", format!("postgres://me@localhost/{database}?schema=a")),
                ("PATH", format!("{top}/node_modules/.bin:/usr/bin")),
            ]
        };
        let places = [
            given(MAIN, "4000", "shop"),
            given("/trees/shop-1", "20010", "shop_20010"),
            given("/trees/shop-2", "20020", "shop_20020"),
        ];
        for from in &places {
            let from = from.each_ref().map(|(name, value)| (*name, &**value));
            for (own, expected) in [None, Some(&slots[0]), Some(&slots[1])].into_iter().zip(&places) {
                let found = after(&from, &slots, own);
                for (name, value) in expected {
                    assert_eq!(found[*name], *value, "{name} from {from:?}");
                }
            }
        }
    }

    #[test]
    fn what_leads_nowhere_stays() {
        let slots = [checkout("shop-1", 20_010)];
        let given = [("API_PORT", "4001"), ("DATABASE_URL", "postgres://localhost/shop_test"), ("LOG_LEVEL", "warn")];
        let found = after(&given, &slots, Some(&slots[0]));
        assert_eq!(given.map(|(name, _)| &*found[name]), given.map(|(_, value)| value));
    }

    #[test]
    fn what_was_loaded_from_a_file_of_the_main_checkout_only_stays_if_that_file_says_the_same_here() {
        // Nobody can compare what a command says, and a password is no reference.
        let same = "PASSWORD='a$B'\nURL=http://localhost:4000\n";
        let commands = "C=$(one)\nD=$(two)\nE=$(three)\nF=$(four)\nG=$(five)\n";
        let local = "H=1\nMAIL_URL=http://localhost:4000/mail\n";
        let in_main = [(".env", &*format!("A=1\nB=1\n{same}{commands}")), (".env.local", local), ("api/.env", "I=1\n")];
        let (dir, own) = with_files(&in_main, &[(".env", &format!("A=2\n{same}")), ("api/.env", "I=2\n")]);
        let found = |given: &[(&str, &str)]| {
            let mut found = started(&variables(given), &[], &dir.path().join("shop"), Some(&own));
            found.retain(|name, _| given.iter().any(|(given, _)| name == given));
            found
        };
        let given = [("A", "1"), ("B", "1"), ("H", "1"), ("I", "1"), ("MAIL_URL", "http://localhost:4000/mail")];
        let same = [("PASSWORD", "a$B"), ("URL", "http://localhost:4000")];
        // No file here sets one of them, but it leads to a server of this checkout.
        let ours = [("MAIL_URL", "http://localhost:20010/mail"), same[0], ("URL", "http://localhost:20010")];
        assert_eq!(found(&[&given[..], &same].concat()), variables(&ours));
        // One value is the same by chance if the shell has none of the others.
        for chosen in [&[("A", "3"), ("B", "3"), ("I", "3"), ("J", "1")][..], &[("A", "1"), ("J", "1")]] {
            assert_eq!(found(chosen), variables(chosen));
        }
    }

    #[test]
    fn an_edit_of_a_file_counts_although_another_file_is_about_the_same_variables() {
        // The first one replaces some of them on this machine, and the second one repeats most of them for tests.
        for (other, text, b, c) in [(".env.local", "B=2\nC=2\n", "2", "2"), (".env.test", "A=1\nB=1\nC=2\n", "1", "1")]
        {
            let in_main = [(".env", "A=1\nB=1\nC=1\n"), (other, text)];
            let (dir, own) = with_files(&in_main, &[(".env", "A=2\nB=1\nC=1\n"), (other, text)]);
            let mut found =
                started(&variables(&[("A", "1"), ("B", b), ("C", c)]), &[], &dir.path().join("shop"), Some(&own));
            found.retain(|name, _| name.len() == 1);
            assert_eq!(found, variables(&[("B", b), ("C", c)]), "{other}");
        }
    }

    #[test]
    fn what_leads_to_something_that_only_the_main_checkout_has_is_not_passed_on() {
        let urls = "DATABASE_URL=postgres://localhost/shop_dev\nMAIL_URL=http://localhost:9025\n";
        let own = "DATABASE_URL=postgres://localhost/shop_v2\nMAIL_URL=http://localhost:9025\n";
        let (dir, own) = with_files(&[(".env", &format!("{urls}DOCS_PORT=9100\n"))], &[(".env", own)]);
        let given = variables(&[
            ("ADMIN_DATABASE_URL", "postgres://admin@localhost/shop_dev"),
            ("INBOX", "http://localhost:9025/inbox"),
            ("PORT", "9100"),
            ("TEST_DATABASE_URL", "postgres://localhost/shop_test"),
        ]);
        let (found, left_out) = wanted(&given, &[], &[], &dir.path().join("shop"), Some(&own), &BTreeSet::new());
        assert_eq!(given.keys().filter(|name| !found.contains_key(*name)).collect::<Vec<_>>(), ["ADMIN_DATABASE_URL"]);
        // Instead of another one, the checkout has a port of its own.
        assert_eq!((left_out, &*found["PORT"]), (["ADMIN_DATABASE_URL".to_owned()].into(), "20010"));
    }

    #[test]
    fn what_a_file_sets_here_too_counts_as_replaced_and_not_as_left_out() {
        let in_main = "API_PORT=4500\nMETRICS_URL=http://localhost:4500/metrics\n";
        let (dir, own) = with_files(&[(".env", in_main)], &[(".env", "API_PORT=20010\n")]);
        let (given, main) = (dotenv::variables(in_main), dir.path().join("shop"));
        let (found, left_out) = wanted(&given, &[], &[], &main, Some(&own), &BTreeSet::new());
        assert!(!found.contains_key("API_PORT") && !found.contains_key("METRICS_URL"), "{found:?}");
        assert_eq!(left_out, ["METRICS_URL".to_owned()].into());
    }

    #[test]
    fn what_we_have_changed_is_decided_anew_and_can_be_undone() {
        let given = [("CARGO_TARGET_DIR", "/fast"), ("DATABASE_URL", "postgres://localhost/shop"), ("PORT", "3000")];
        let old = Slot { cargo: Some("target".into()), ..checkout("shop-1", 20_010) };
        let first = started(&variables(&given), std::slice::from_ref(&old), Path::new(MAIN), Some(&old));
        assert_eq!(first["DATABASE_URL"], "postgres://localhost/shop_20010");
        // The next branch in this directory has another database, and nobody knows the old one any more.
        let databases = [((5432, "shop".into()), "shop_next".into())].into();
        let new = Slot { changes: Changes { databases, ..old.changes.clone() }, ..old };
        let second = started(&first, std::slice::from_ref(&new), Path::new(MAIN), Some(&new));
        assert_eq!(second["DATABASE_URL"], "postgres://localhost/shop_next");
        assert_eq!(started(&second, std::slice::from_ref(&new), Path::new(MAIN), Some(&new)), second);
        for shell in [&first, &second] {
            assert_eq!(before(shell), variables(&given));
        }
    }

    #[test]
    fn a_record_that_would_keep_programs_from_starting_is_left_out() {
        let own = checkout("shop-1", 20_010);
        let has_record = |length: usize| {
            let given = variables(&[("DATA", &format!("{MAIN}/{}", "a".repeat(length)))]);
            let found = started(&given, std::slice::from_ref(&own), Path::new(MAIN), Some(&own));
            assert!(found["DATA"].starts_with("/trees/shop-1/"));
            found.contains_key(RECORD)
        };
        // Variables are shorter on Windows.
        assert_eq!([100, 15_000, 60_000].map(has_record), [true, !cfg!(windows), false]);
    }

    #[test]
    fn what_somebody_has_set_after_us_stays() {
        let own = checkout("shop-1", 20_010);
        let given = variables(&[("API_PORT", "4000"), ("API_URL", "http://localhost:4000"), ("DIRENV_DIR", "-/a")]);
        let mut shell = started(&given, std::slice::from_ref(&own), Path::new(MAIN), Some(&own));
        shell.extend(variables(&[("API_URL", "http://localhost:20010/v2"), ("DIRENV_DIR", "-/b")]));
        shell.remove("API_PORT");
        let found = before(&shell);
        assert_eq!(found, variables(&[("API_URL", "http://localhost:20010/v2"), ("DIRENV_DIR", "-/b")]));
    }

    #[test]
    fn a_list_to_which_somebody_has_added_something_loses_only_what_is_ours() {
        let dir = std::env::temp_dir();
        let list = |names: &[&str]| {
            let list = std::env::join_paths(names.iter().map(|name| dir.join(name))).unwrap();
            list.into_string().unwrap()
        };
        let found = without_ours(&list(&["new", "x", "usual", "x"]), &list(&["x", "usual"]), &list(&["main", "usual"]));
        assert_eq!(found, list(&["new", "main", "usual", "main"]));
        let [now, ours] = ["https://localhost:20010/v1", "http://localhost:20010/v1"];
        for old in ["http://localhost:4000/v1", "https://staging.example.com:8443/v1"] {
            assert_eq!(without_ours(now, ours, old), now);
        }
    }

    #[test]
    fn cargo_builds_in_the_checkout_and_not_where_all_would_build() {
        let own = Slot { cargo: Some(Path::new("api").join("target")), ..checkout("shop-1", 20_010) };
        let slots = [own, checkout("shop-2", 20_020)];
        let place = |value: &str, own| after(&[("CARGO_TARGET_DIR", value)], &slots, own).remove("CARGO_TARGET_DIR");
        let target = slots[0].path.join("api").join("target").to_string_lossy().into_owned();
        for common in ["/fast/common", "../common"] {
            assert_eq!(place(common, Some(&slots[0])).as_ref(), Some(&target));
            // Without a crate in it, Cargo may work for another project.
            assert_eq!(place(common, Some(&slots[1])).as_deref(), Some(common));
            assert_eq!(place(common, None).as_deref(), Some(common));
        }
        for own in ["", "other", "/trees/shop-1/other"] {
            assert_eq!(place(own, Some(&slots[0])).as_deref(), Some(own));
        }
    }

    #[test]
    fn what_only_another_checkout_has_is_not_passed_on() {
        let old = Slot { changes: Changes::default(), variables: Variables::new(), ..slot("shop-2") };
        let slots = [checkout("shop-1", 20_010), old];
        let given = [("API_PORT", "20010"), ("PORT", "20010"), ("AGENTREE_PORT", "20010"), ("A", "1")];
        assert_eq!(after(&given, &slots, Some(&slots[1])), variables(&[("A", "1")]));
    }

    #[test]
    fn direnv_only_forgets_what_it_has_loaded_in_another_checkout() {
        let slots = [checkout("shop-1", 20_010), checkout("shop-2", 20_020)];
        let is_left = |dir: &str, own| {
            let found = after(&[("DIRENV_DIR", dir), ("DIRENV_DIFF", "1")], &slots, own);
            ["DIRENV_DIR", "DIRENV_DIFF"].map(|name| found.contains_key(name))
        };
        let own = Some(&slots[0]);
        for (dir, own, expected) in [
            ("-/src/shop", own, false),
            ("-/trees/shop-2/api", own, false),
            ("-/trees/shop-1", None, false),
            ("-/trees/shop-1/api", own, true),
            // Settings for all projects of the user.
            ("-/src", own, true),
            ("-/src/shop", None, true),
        ] {
            assert_eq!(is_left(dir, own), [expected; 2], "{dir}");
        }
        // While it loads a file, it has only set what it watches.
        assert_eq!(after(&[("DIRENV_WATCHES", "1")], &slots, own)["DIRENV_WATCHES"], "1");
    }

    #[test]
    fn compose_gets_the_project_only_from_the_own_checkout() {
        let slots = [checkout("shop-1", 20_010)];
        let given = |project| [(compose::NAME, project), (compose::FILES, "compose.yaml"), ("A", "1")];
        let is_left = |project, own| after(&given(project), &slots, own).contains_key(compose::FILES);
        assert!(!is_left("shop", Some(&slots[0])) && !is_left("shop-1-1f3a", Some(&slots[0])));
        assert!(is_left("shop", None) && !is_left("shop-1-1f3a", None));
    }

    #[test]
    fn compose_gets_the_project_from_variables_if_the_shell_keeps_it_from_reading_our_file() {
        let settings = [(compose::FILES, "/trees/shop-1/compose.yaml:/hidden.yaml"), (compose::NAME, "shop-1-1f3a")];
        let own = Slot { compose_variables: variables(&settings), ..checkout("shop-1", 20_010) };
        let found = |name| {
            let mut found = after(&[(name, "1"), (compose::FILES, "a.yaml")], &[], Some(&own));
            found.retain(|name, _| [compose::FILES, compose::NAME].contains(&&**name));
            found
        };
        for name in WITHOUT_ENV {
            assert_eq!(found(name), own.compose_variables, "{name}");
        }
        assert_eq!(found("COMPOSE_PROFILES"), Variables::new());
    }

    /// The address that programs get if the checkout has this text in a tracked file, and another address in a second one.
    fn address(text: &str, given: &[(&str, &str)]) -> Option<String> {
        let (_dir, own) = with_files(&[], &[(".env", text), (".env.test", "API_URL=http://localhost:4000/v1\n")]);
        let tracked = [".env", ".env.test"].map(|path| (path.into(), ["API_URL".to_owned()].into())).into();
        let own = Slot { tracked, ..own };
        after(given, std::slice::from_ref(&own), Some(&own)).remove("API_URL")
    }

    #[test]
    fn a_value_in_a_tracked_file_is_corrected_as_it_is_at_the_moment() {
        let text = "VERSION=v2\nAPI_URL=\"http://localhost:4000/${VERSION}\"\n";
        assert_eq!(address(text, &[]).as_deref(), Some("http://localhost:20010/v2"));
        assert_eq!(address("A=1\n", &[]).as_deref(), Some("http://localhost:20010/v1"));
        // The program knows more than we do about the first one, and nothing is prepared for the other one. What the second
        // file says is not meant for it.
        for text in ["API_URL=http://${API_HOST}:4000\n", "API_URL=http://localhost:4500/v1\n"] {
            assert_eq!(address(text, &[]), None);
        }
    }

    #[test]
    fn a_new_address_in_a_tracked_file_is_unplanned() {
        let before = "API_PORT=4000\nDB_NAME=shop\nLEVEL=info\nSEARCH_PORT=9200\n";
        let dir = repo(&[(".env", before)]);
        let own = Slot {
            path: dir.path().into(),
            // Git has ignored the second one.
            env_files: [(".env".into(), dotenv::variables(before)), (".env.local".into(), Variables::new())].into(),
            tracked: [(".env".into(), ["API_PORT", "DB_NAME"].map(String::from).into())].into(),
            ..checkout("shop-1", 20_010)
        };
        let repo = Repo::find(dir.path()).unwrap();
        let edited = |from: &str, to: &str| before.replace(from, to);
        let added = |line: &str| format!("{before}{line}\n");
        let docs = "DOCS_URL=http://localhost:${API_PORT}/docs\n";
        for (path, text, expected) in [
            (".env", before.to_owned(), &[][..]),
            (".env", edited("LEVEL=info\n", ""), &[]),
            (".env", edited("4000", "4500"), &["API_PORT"]),
            // In another file or in the program, there may be a server for it.
            (".env", edited("shop", "shop_next"), &["DB_NAME"]),
            (".env", edited("9200", "9300"), &["SEARCH_PORT"]),
            (".env", added("DOCS_URL=http://localhost:4000/docs"), &["DOCS_URL"]),
            (".env", added(docs), &[]),
            (".env", added(docs).replace("4000", "4500"), &["API_PORT", "DOCS_URL"]),
            ("api/.env", "TEST_PORT=4700\n".to_owned(), &["TEST_PORT"]),
            (".env.local", "API_PORT=4500\nLEVEL=info\n".to_owned(), &["API_PORT"]),
        ] {
            write(dir.path(), &[(".env", before), (path, &text)]);
            run(dir.path(), &["add", "-f", ".env", path]).unwrap();
            let expected = expected.iter().map(|name| (*name).to_owned()).collect();
            assert_eq!(unplanned(&repo, &own), expected, "{path}: {text}");
            // Without git, somebody here has written it.
            run(dir.path(), &["rm", "-q", "--cached", path]).unwrap();
            assert_eq!(unplanned(&repo, &own), BTreeSet::new(), "{path}: {text}");
            std::fs::remove_file(dir.path().join(path)).unwrap();
        }
    }

    #[test]
    fn a_value_that_the_user_sets_for_one_call_counts_more_than_a_tracked_file() {
        let given = [("API_URL", "https://staging.example.com")];
        assert_eq!(address("API_URL=http://localhost:4000\n", &given).as_deref(), Some(given[0].1));
    }
}
