//! What agentree prints.
//!
//! Results that a script may want go to the standard output, everything for people to the standard error
//! output. Every error says what to do next, as a command that can be copied.

use crate::path::file_name;
use crate::pool::{Given, KEPT_DAYS, Pool, Released, Source, Wish, is_busy_elsewhere};
use crate::prepare::Target;
use crate::procs::Process;
use crate::shell::{line_in, quoted};
use crate::state::{Phase, Slot, Start, now};
use crate::visitors::{around, glance, names};
use crate::{agents, fsx, git, inherit, work};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A duration as people say it, in one unit.
pub fn duration(time: Duration) -> String {
    let seconds = time.as_secs();
    let (count, unit) = match seconds {
        0..60 => (seconds, "s"),
        60..3600 => (seconds / 60, "min"),
        3600..86_400 => (seconds / 3600, "h"),
        _ => (seconds / 86_400, "days"),
    };
    if (count, unit) == (1, "days") { "1 day".into() } else { format!("{count} {unit}") }
}

/// Names in a sentence. One of many is enough to see what it is about.
pub fn some_of(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [name] => name.clone(),
        [first, second] => format!("{first} and {second}"),
        [first, others @ ..] => format!("{first} and {} more", others.len()),
    }
}

/// The ports that the configuration names, each with its variable.
fn named_ports(slot: &Slot) -> impl Iterator<Item = (u16, String)> {
    let named = slot.variables.iter().filter(|(name, _)| name.starts_with("AGENTREE_PORT_"));
    named.filter_map(|(name, port)| Some((port.parse().ok()?, name.clone())))
}

fn directory_of(start: &Start) -> String {
    if start.dir == Path::new("") { ".".into() } else { start.dir.display().to_string() }
}

/// The ports of the project's servers, the one first that people most likely mean, each with its directory. If we have
/// found none, these are the ports that the configuration names.
fn servers(slot: &Slot) -> Vec<(u16, String)> {
    if slot.start.is_empty() {
        return named_ports(slot).collect();
    }
    slot.start.iter().map(|start| (start.port, directory_of(start))).collect()
}

/// The address of the server that people most likely mean.
pub fn url(slot: &Slot) -> String {
    format!("http://localhost:{}", servers(slot).first().map_or(slot.base_port, |(port, _)| *port))
}

/// What is not clear about [the address](url).
pub fn about_url(slot: &Slot) -> String {
    match &servers(slot)[..] {
        [] => "agentree has found no server in this project; this is the first port of the checkout\n".into(),
        [_] => String::new(),
        [(_, first), others @ ..] => {
            let others: Vec<String> =
                others.iter().map(|(port, place)| format!("http://localhost:{port} ({place})")).collect();
            harmless(&format!("this is the address for {first}; others: {}\n", others.join(", ")))
        }
    }
}

fn last_port(slot: &Slot) -> u16 {
    slot.base_port + crate::ports::BLOCK - 1
}

fn ports(slot: &Slot) -> String {
    if slot.base_port == 0 { "none".into() } else { format!("{} to {}", slot.base_port, last_port(slot)) }
}

fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

/// A program that uses a checkout at the moment, unless it is one that has started us.
fn user(slot: &Slot) -> Option<String> {
    let (user, process) = slot.users().find(|(_, process)| !agents::is_ours(process.pid))?;
    Some(format!("{} (pid {})", user.name, process.pid))
}

/// A name in a text may come from a branch of somebody else, and must not control the terminal.
fn harmless(text: &str) -> String {
    let is_harmless = |c: char| !c.is_control() || matches!(c, '\n' | '\t');
    let shown = |c: char| if is_harmless(c) { c.to_string() } else { c.escape_default().to_string() };
    text.chars().map(shown).collect()
}

/// Adds a labelled line. Further lines of the text are indented.
fn line(out: &mut String, label: &str, text: &str) {
    let text = harmless(text);
    let mut lines = text.lines();
    let _ = writeln!(out, "  {label:<6} {}", lines.next().unwrap_or_default());
    for more in lines {
        let _ = writeln!(out, "         {more}");
    }
}

/// Everything that somebody needs to know to work in a checkout.
fn details(slot: &Slot) -> String {
    let mut out = String::new();
    for start in slot.start.iter().take(5) {
        line(&mut out, "start", &line_in(&start.dir, &start.command));
    }
    if let Some(first) = slot.start.first() {
        let place = if slot.start.len() > 1 { format!(" ({})", directory_of(first)) } else { String::new() };
        line(&mut out, "url", &(url(slot) + &place));
    }
    for (port, name) in named_ports(slot) {
        line(&mut out, "port", &format!("localhost:{port} ({name})"));
    }
    for (name, source) in slot.copies() {
        let origin = source.map_or_else(|| "made by the project".into(), |source| format!("copy of {source}"));
        line(&mut out, "db", &format!("{name} ({origin})"));
    }
    for share in &slot.redis {
        line(&mut out, "db", &format!("Redis database {} (empty, instead of {})", share.number, share.source));
    }
    out
}

/// Tells about a checkout that is ready.
pub fn given(pool: &Pool, wish: &Wish, given: &Given, took: Duration) -> String {
    let (slot, name) = (&given.slot, given.slot.name());
    let mut first = format!("{name}: ");
    match &given.origin {
        Some(Target::New { base, .. }) => {
            let here = git::git_dir(&pool.repo.here).and_then(|dir| git::head(&dir));
            let from = match (wish.from, here) {
                (Some(from), _) => from.to_owned(),
                (None, Ok(git::Head::Branch(branch))) => branch,
                _ => "HEAD".into(),
            };
            let _ = write!(first, "new branch from {from} ({}), ", short(base));
        }
        Some(Target::Track { remote, .. }) => {
            let _ = write!(first, "from {remote}, ");
        }
        Some(Target::Detached(commit)) => {
            let _ = write!(first, "commit {}, ", short(commit));
        }
        Some(Target::Branch(_)) | None => {}
    }
    match given.source {
        Source::Grown | Source::Reused => {
            let _ = write!(first, "ready in {:.1}s", took.as_secs_f64());
        }
        Source::Known => first.push_str("ready"),
        Source::Returned => first.push_str("ready again, as it was left"),
    }
    if let Some(branch) = pool.branch_of(slot).filter(|branch| branch != name && !wish.is_detached) {
        let _ = write!(first, "; {branch} is checked out");
    }
    if let Some(user) = user(slot) {
        let _ = write!(first, ", in use by {user}");
    }
    let mut out = first + "\n" + &details(slot);
    if slot.start.is_empty() {
        line(&mut out, "ports", &ports(slot));
    }
    given.report.notes.iter().for_each(|note| line(&mut out, "note", note));
    given.report.problems.iter().for_each(|problem| line(&mut out, "failed", problem));
    if !given.report.problems.is_empty() {
        line(&mut out, "", &format!("to try that again: agentree new {}", pool.word_for(slot)));
    }
    out
}

/// Tells which variables a command in a checkout does not get although we do, see [`inherit::adapt`].
pub fn left_out(pool: &Pool, slot: &Slot, names: &BTreeSet<String>) -> String {
    let mut out = String::new();
    if let Some(first) = names.first() {
        let (word, all) = (pool.word_for(slot), names.iter().map(String::as_str).collect::<Vec<_>>().join(", "));
        let way = if cfg!(windows) {
            format!("in the shell that this starts: agentree run {word}")
        } else {
            format!("agentree run {word} -- env {first}=... command")
        };
        let what =
            "the command does not get these variables, because they lead to a server or a database of another checkout";
        line(&mut out, "note", &format!("{what}: {all}; to set one all the same: {way}"));
    }
    out
}

/// Whether a checkout is being prepared, or would be if nobody had interrupted that.
fn is_unfinished(slot: &Slot) -> bool {
    slot.is_begun() || slot.is_unfinished()
}

/// Whether somebody prepares a checkout at the moment.
fn is_in_work(pool: &Pool, slot: &Slot) -> bool {
    is_unfinished(slot) && (pool.store.is_in_work(&slot.id) || is_busy_elsewhere(slot))
}

/// The same for programs.
pub fn json(pool: &Pool, slot: &Slot, report: Option<&crate::prepare::Report>) -> Value {
    let start =
        slot.start.iter().map(|start| json!({ "dir": start.dir, "command": start.command, "port": start.port }));
    let databases = slot.copies().into_iter().map(|(name, source)| json!({ "name": name, "source": source }));
    let redis = slot.redis.iter();
    let redis = redis.map(|share| json!({ "port": share.port, "number": share.number, "source": share.source }));
    let has_ports = crate::ports::seem_ours(slot.base_port, &pool.store.file(&slot.id));
    json!({
        "name": pool.name_of(slot),
        "branch": pool.branch_of(slot),
        "path": slot.path,
        "state": state(pool, slot),
        "url": has_ports.then(|| url(slot)),
        "ports": has_ports.then(|| [slot.base_port, last_port(slot)]),
        "start": start.collect::<Vec<_>>(),
        "databases": databases.collect::<Vec<_>>(),
        "redis": redis.collect::<Vec<_>>(),
        "variables": inherit::variables_of(slot),
        "notes": report.map_or(&slot.notes, |report| &report.notes),
        "problems": slot.problems,
    })
}

fn state(pool: &Pool, slot: &Slot) -> &'static str {
    match slot.phase {
        Phase::Chosen | Phase::Changing | Phase::Ready if is_unfinished(slot) => {
            if is_in_work(pool, slot) {
                "changing"
            } else {
                "interrupted"
            }
        }
        Phase::Chosen | Phase::Changing | Phase::Ready | Phase::Kept if !slot.path.exists() || pool.is_lost(slot) => {
            "missing"
        }
        Phase::Chosen | Phase::Changing | Phase::Ready => "ready",
        Phase::Kept if slot.is_partial() => "interrupted",
        Phase::Kept => "kept",
        Phase::Free => "free",
        Phase::Trash => "deleted",
    }
}

/// Tells about a checkout that was given back.
pub fn released(pool: &Pool, released: &Released) -> String {
    let (slot, name) = (&released.slot, &released.name);
    if slot.adopted || released.is_missing {
        return deleted(released);
    }
    let mut out = format!("{name}: given back");
    if !released.work.is_empty() {
        let kept = pool.store.load(&slot.id);
        let _ = writeln!(out, ", with {}", released.work.join(", "));
        line(&mut out, "kept", &format!("for {KEPT_DAYS} days in {}", slot.path.display()));
        line(&mut out, "", &format!("to go on: agentree new {}", pool.word_for(kept.as_ref().unwrap_or(slot))));
        line(&mut out, "", &format!("to delete it: agentree rm --purge {}", quoted(&slot.id)));
        about_rest(&mut out, released);
        about_services(&mut out, released);
        return out;
    }
    if let (Some(branch), false) = (&released.branch, released.is_branch_deleted) {
        // Somebody may have switched to another branch in the checkout.
        let which = if branch == slot.name() { "branch".into() } else { format!("branch {branch}") };
        let _ = write!(out, ", {which} kept");
        match unpushed(&pool.repo.main, branch) {
            Some(0) | None => {}
            Some(1) => out.push_str(" (1 commit that no remote has)"),
            Some(count) => {
                let _ = write!(out, " ({count} commits that no remote has)");
            }
        }
    }
    about_branch(&mut out, released);
    about_rest(&mut out, released);
    about_services(&mut out, released);
    out
}

/// Tells about a checkout that is gone, or that agentree no longer looks after.
pub fn deleted(released: &Released) -> String {
    let (name, place) = (&released.name, released.slot.path.display());
    let mut out = match () {
        () if released.slot.phase == Phase::Chosen => {
            format!("{name}: given back before its preparation began, so nothing is deleted")
        }
        () if released.is_missing && fsx::exists(&released.slot.path) => {
            format!("{name}: forgotten; there is something else in its place, which stays: {place}")
        }
        () if released.is_missing => format!("{name}: forgotten; its directory was not there any more: {place}"),
        () if released.slot.adopted => {
            format!("{name}: no longer prepared by agentree; the directory stays: {place}")
        }
        () => format!("{name}: deleted {place}"),
    };
    if !released.slot.adopted && !released.is_branch_deleted && released.branch.is_some() {
        out.push_str("; branch kept");
    }
    about_branch(&mut out, released);
    about_rest(&mut out, released);
    about_services(&mut out, released);
    if let Some(users) = &released.left {
        line(&mut out, "note", &format!("still running: {users}"));
    }
    if released.slot.adopted && !released.is_missing && !released.slot.arriving.is_empty() {
        let text = "its preparation was interrupted, so copies from the main checkout may be incomplete there";
        line(&mut out, "note", text);
    }
    if !released.settings.is_empty() {
        let files: Vec<_> = released.settings.iter().map(|path| path.to_string_lossy()).collect();
        line(&mut out, "note", &format!("ports and databases in {} are those from before again", files.join(", ")));
    }
    out
}

/// Ends the first line.
fn about_branch(out: &mut String, released: &Released) {
    out.push_str(if released.is_branch_deleted {
        "; the branch had no commits of its own and was deleted\n"
    } else {
        "\n"
    });
}

/// Tells where the rest is of what somebody has made.
fn about_rest(out: &mut String, released: &Released) {
    released.commits.iter().for_each(|commit| line(out, "kept", commit));
    if let Some(aside) = &released.aside {
        let names: Vec<_> = aside.files.iter().take(3).map(|path| path.to_string_lossy()).collect();
        let more = if aside.files.len() > 3 { ", …" } else { "" };
        let (names, place) = (names.join(", "), aside.dir.display());
        line(out, "kept", &format!("{names}{more} for {KEPT_DAYS} days in {place}"));
    }
}

/// Tells what ends together with a checkout, or stays with it because there is work.
fn about_services(out: &mut String, released: &Released) {
    let (slot, is_kept) = (&released.slot, !released.work.is_empty());
    if !released.stopped.is_empty() {
        line(out, "ended", &names(&released.stopped));
    }
    let copies = slot.copies().into_keys().map(|name| ("db", name.to_owned()));
    let redis = slot.redis.iter().map(|share| ("db", format!("Redis database {}", share.number)));
    let volumes = released.volumes.iter().map(|name| ("volume", name.clone()));
    let others = slot.databases.iter().filter(|copy| copy.origin.is_none());
    let others = others.map(|copy| ("db", format!("{}, if the project has made it,", copy.name)));
    let data: Vec<(&str, String)> = copies.chain(redis).chain(volumes).chain(others).collect();
    let fate = if is_kept { "is kept as long as the checkout" } else { "is deleted with everything in it" };
    for (kind, name) in &data {
        line(out, kind, &format!("{name} {fate}"));
    }
    if !data.is_empty() && !is_kept {
        line(out, "", "if one cannot be deleted, agentree ls says why");
    }
}

/// Commits of a branch that no remote has. `None` if there is no remote.
fn unpushed(main: &Path, branch: &str) -> Option<u32> {
    let remotes = git::run(main, &["for-each-ref", "--count=1", "refs/remotes"]).ok()?;
    let args = ["rev-list", "--count", &format!("refs/heads/{branch}"), "--not", "--remotes"];
    if remotes.is_empty() { None } else { git::run(main, &args).ok()?.parse().ok() }
}

/// Checkouts that wait for a branch, and those that belong to one. Others are of no interest: they are being
/// renamed or deleted, or somebody has deleted an unused one.
pub fn free_and_used(pool: &Pool) -> (Vec<Slot>, Vec<Slot>) {
    let is_used = |slot: &Slot| slot.lease.is_some() && !matches!(slot.phase, Phase::Trash | Phase::Free);
    let slots = pool.slots().into_iter().filter(|slot| slot.is_unused() || is_used(slot));
    slots.partition(|slot| slot.phase == Phase::Free)
}

/// The list of checkouts.
pub fn list(pool: &Pool) -> String {
    let (free, used) = free_and_used(pool);
    let has_server = |slot: &Slot| !slot.start.is_empty();
    let place = if used.iter().any(has_server) { "URL" } else { "PORTS" };
    let mut rows = vec![["BRANCH", "STATE", place, "PATH"].map(str::to_owned)];
    // Not later, because these threads start programs themselves. They also look for checkouts that were moved, and lock
    // those for a moment.
    let programs = around(&used);
    let busy: HashSet<&str> = used.iter().filter(|slot| is_in_work(pool, slot)).map(|slot| &*slot.id).collect();
    let described = std::thread::scope(|scope| {
        let describe = |slot| describe(pool, slot, busy.contains(&*slot.id), &programs);
        let describe: Vec<_> = used.iter().map(|slot| scope.spawn(move || describe(slot))).collect();
        describe.into_iter().map(|thread| thread.join().unwrap_or_default()).collect::<Vec<_>>()
    });
    for (slot, state) in used.iter().zip(described) {
        let place = if has_server(slot) { url(slot) } else { ports(slot) };
        rows.push([title(pool, slot), state, place, slot.path.display().to_string()]);
    }
    let mut out = String::new();
    if used.is_empty() {
        out.push_str("no checkouts; make one with: agentree new <branch>\n");
    } else {
        let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0);
        let widths = [width(0), width(1), width(2)];
        for [name, state, place, path] in &rows {
            let _ = writeln!(out, "{name:<0$}  {state:<1$}  {place:<2$}  {path}", widths[0], widths[1], widths[2]);
        }
    }
    let ids = free.iter().map(|slot| quoted(&slot.id)).collect::<Vec<_>>().join(" ");
    let waiting = match free.len() {
        0 => String::new(),
        1 => format!("1 unused checkout waits for the next branch; to delete it: agentree rm --purge {ids}\n"),
        count => {
            format!("{count} unused checkouts wait for the next branches; to delete them: agentree rm --purge {ids}\n")
        }
    };
    out.push_str(&waiting);
    let kept = format!("kept for {KEPT_DAYS} days in {}", pool.store.kept().display());
    match pool.asides().iter().filter(|aside| !aside.files.is_empty()).count() {
        0 => {}
        1 => {
            let _ = writeln!(out, "files from an earlier checkout are {kept}");
        }
        count => {
            let _ = writeln!(out, "files from {count} earlier checkouts are {kept}");
        }
    }
    for orphan in pool.orphans() {
        let _ = writeln!(out, "{}", pool.about_orphan(&orphan));
    }
    for unreadable in pool.about_unreadable() {
        let _ = writeln!(out, "{unreadable}");
    }
    // What could not be deleted, such as databases. If a server does not run, several checkouts have the same problem.
    let trash = pool.store.all().into_iter().filter(|slot| slot.phase == Phase::Trash);
    for problem in trash.flat_map(|slot| slot.problems).collect::<BTreeSet<_>>() {
        let _ = writeln!(out, "{problem}");
    }
    let left = pool.store.undeletable();
    if fsx::exists(&left) {
        let place = quoted(&left.to_string_lossy());
        let _ = writeln!(out, "only an administrator can delete what is left of earlier checkouts: sudo rm -r {place}");
    }
    out
}

/// The name of a checkout in the list. There may be a branch with the name of one that has only a commit.
fn title(pool: &Pool, slot: &Slot) -> String {
    let name = pool.name_of(slot);
    match pool.head_of(slot) {
        // Until it is ready, there may be none in one that is for a branch.
        Some(git::Head::Detached(commit)) if !slot.is_begun() && !commit.starts_with(&name) => {
            format!("{name} at {}", short(&commit))
        }
        _ => name,
    }
}

/// The state of a checkout in a few words. `programs` are those [around it](around).
fn describe(pool: &Pool, slot: &Slot, is_in_work: bool, programs: &[(Process, PathBuf)]) -> String {
    // The day that has begun counts, as in the promise that `rm` makes.
    let days = || (slot.used + KEPT_DAYS * 86_400).saturating_sub(now()).div_ceil(86_400).max(1);
    let left = || duration(Duration::from_secs(days() * 86_400));
    let lost = if slot.path.exists() { "replaced by another checkout" } else { "directory is missing" };
    match slot.phase {
        _ if is_in_work => "being prepared".into(),
        _ if pool.is_hidden(slot) => "cannot be seen from here".into(),
        Phase::Chosen | Phase::Changing => "preparation was interrupted".into(),
        Phase::Kept if pool.is_lost(slot) => format!("{lost}, forgotten in {}", left()),
        Phase::Kept if slot.is_partial() => format!("preparation was interrupted, kept for {}", left()),
        Phase::Kept => format!("given back, kept for {}", left()),
        _ if pool.is_lost(slot) => lost.into(),
        _ => {
            let mut parts = Vec::new();
            parts.extend(slot.is_used_elsewhere().then(|| "used elsewhere".to_owned()));
            match work::glance(&pool.repo, &slot.path) {
                // Names of files would make the table too wide.
                Ok(found) => {
                    parts.extend(found.work.iter().map(|work| work.split(" (").next().unwrap_or(work).to_owned()));
                }
                Err(_) if !pool.is_connected(slot) => {
                    parts.push(format!(
                        "git does not know it any more; to repair that: agentree new {}",
                        pool.word_for(slot)
                    ));
                }
                Err(error) => parts.push(format!("cannot be read: {}", error.root_cause())),
            }
            if slot.copied.is_some() {
                parts.push(format!("copied; to set it up: agentree new {}", pool.word_for(slot)));
            } else if !crate::ports::seem_ours(slot.base_port, &pool.store.file(&slot.id)) {
                parts.push(format!(
                    "another checkout has its ports; to get others: agentree new {}",
                    pool.word_for(slot)
                ));
            } else if !slot.problems.is_empty() {
                let is_interrupted = slot.is_unfinished();
                parts.push(if is_interrupted { "preparation was interrupted" } else { "a step has failed" }.into());
            }
            if parts.is_empty() {
                parts.push("clean".into());
            }
            match &glance(slot, programs)[..] {
                [] => {}
                [guest] => parts.push(format!("{guest} runs there")),
                guests => parts.push(format!("{} run there", some_of(guests))),
            }
            parts.join(", ")
        }
    }
}

/// What a coding agent must know about the checkout it works in.
pub fn context(slot: &Slot) -> String {
    let has_databases = !(slot.copies().is_empty() && slot.redis.is_empty());
    let mut out = format!(
        "This checkout ({}, for {}) was prepared by agentree. Its files, packages, build cache and ports are its own{}. \
         Database servers and other services that are not named here are shared with the main checkout, so what you \
         change there affects others.\n",
        file_name(&slot.path),
        slot.name(),
        if has_databases { ", and so are the databases below" } else { "" },
    );
    if let Some(user) = user(slot) {
        let _ = writeln!(out, "It is also in use by {user}, so files can change while you work.");
    }
    out.push_str(&details(slot));
    line(&mut out, "ports", &format!("{} belong to this checkout; the usual ones do not", ports(slot)));
    slot.notes.iter().for_each(|note| line(&mut out, "note", note));
    slot.problems.iter().for_each(|problem| line(&mut out, "failed", problem));
    out.push_str("Commit work instead of using git stash: all checkouts share one stash.\n");
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Origin;

    #[test]
    fn duration_uses_one_unit() {
        let texts = [5, 90, 7200, 86_400, 200_000].map(|seconds| duration(Duration::from_secs(seconds)));
        assert_eq!(texts, ["5 s", "1 min", "2 h", "1 day", "2 days"]);
    }

    #[test]
    fn of_many_names_only_the_first_is_said() {
        let names = ["a", "b", "c"].map(str::to_owned);
        assert_eq!([1, 2, 3].map(|count| some_of(&names[..count])), ["a", "a and b", "a and 2 more"]);
    }

    #[test]
    fn an_agent_is_promised_only_databases_that_were_made_for_the_checkout() {
        let other_databases = vec![("shop".into(), "shop_20010".into())];
        let failed = Slot { other_databases, ..crate::state::testing::slot("shop-1") };
        let made = Slot { done: vec![crate::state::database_step("shop_20010")], ..failed.clone() };
        assert!(!context(&failed).contains("so are the databases"), "{}", context(&failed));
        assert!(context(&made).contains("ports are its own, and so are the databases below."), "{}", context(&made));
    }

    #[test]
    fn only_a_copy_is_called_one() {
        let original = crate::dotenv::Postgres {
            host: "localhost".into(),
            port: 5432,
            user: String::new(),
            password: None,
            database: "shop".into(),
        };
        let copy = |name, origin| crate::db::Copy { origin, ..crate::db::Copy::of(&original, name) };
        let origins = [None, Some(Origin::Copied), Some(Origin::Made)];
        let databases = ["a", "b", "c"].into_iter().zip(origins).map(|(name, origin)| copy(name, origin)).collect();
        let slot = Slot { databases, ..crate::state::testing::slot("shop-1") };
        assert_eq!(details(&slot), "  db     b (copy of shop)\n  db     c (made by the project)\n");
    }

    #[test]
    fn a_name_in_a_note_does_not_control_the_terminal() {
        let mut out = String::new();
        line(&mut out, "note", "Cargo builds in /a\u{1b}[2K\rb\nready\t1");
        assert_eq!(out, "  note   Cargo builds in /a\\u{1b}[2K\\rb\n         ready\t1\n");
    }

    #[test]
    fn details_name_the_command_with_its_directory() {
        let start =
            crate::state::Start { dir: "apps/web".into(), command: "pnpm dev --port 20011".into(), port: 20_011 };
        let slot = Slot { start: vec![start.clone()], ..crate::state::testing::slot("shop-1") };
        let expected = "  start  cd apps/web && pnpm dev --port 20011\n  url    http://localhost:20011\n";
        let expected = expected.replace(" && ", crate::shell::THEN);
        assert_eq!(details(&slot), expected);
        let several = Slot { start: vec![start.clone(), start], ..slot };
        assert!(details(&several).ends_with("  url    http://localhost:20011 (apps/web)\n"), "{}", details(&several));
    }

    #[test]
    fn ports_that_the_configuration_names_have_addresses() {
        let ports = [("AGENTREE_PORT", 20_010), ("AGENTREE_PORT_API", 20_010), ("AGENTREE_PORT_WEB", 20_011)];
        let variables = ports.map(|(name, port)| (name.to_owned(), port.to_string())).into();
        let slot = Slot { variables, ..crate::state::testing::slot("shop-1") };
        let expected = "  port   localhost:20010 (AGENTREE_PORT_API)\n  port   localhost:20011 (AGENTREE_PORT_WEB)\n";
        assert_eq!((details(&slot), url(&slot)), (expected.to_owned(), "http://localhost:20010".to_owned()));
        let others = "this is the address for AGENTREE_PORT_API; others: http://localhost:20011 (AGENTREE_PORT_WEB)\n";
        assert_eq!(about_url(&slot), others);
        // A server that we have found is what people mean.
        let start = Start { dir: PathBuf::new(), command: "npm run dev".into(), port: 20_012 };
        let known = Slot { start: vec![start], ..slot };
        assert_eq!((url(&known), about_url(&known)), ("http://localhost:20012".to_owned(), String::new()));
    }
}
