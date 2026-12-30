//! Lets Claude Code work in checkouts of agentree: with `claude --worktree`, for subagents that get a worktree
//! of their own, and whenever else it asks for one.
//!
//! Claude Code runs `agentree hook` for some events and describes each of them as JSON on the standard input.
//!
//! Hooks run outside of the sandbox that may limit the agent's own commands. What the repository contains may
//! have been written by the agent, so nothing of it is run here while there is a sandbox. The agent is told what
//! is left to do instead.

use crate::fsx::{self, Kind};
use crate::git::{self, Head, Repo, run};
use crate::pool::{self, Given, Pool, Request, Wish};
use crate::settings::{self, Settings};
use crate::shell::quoted;
use crate::state::{self, Agent, Lease, Phase, Slot, Stop, now};
use crate::{agents, compose, deps, ports, ui};
use anyhow::{Context, Result, anyhow, bail, ensure};
use memchr::memmem;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Events that we want to hear about, and for which tools if they are about one.
const EVENTS: [(&str, Option<&str>); 6] = [
    ("WorktreeCreate", None),
    ("WorktreeRemove", None),
    ("SessionStart", None),
    ("SubagentStart", None),
    ("SubagentStop", None),
    ("PostToolUse", Some("EnterWorktree")),
];
/// Where Claude Code makes worktrees itself, in the main checkout.
const PLACE: &str = ".claude/worktrees";
/// How old the known state of the remote repository may be. Claude Code has the same limits.
const FETCH_AFTER: u64 = 24 * 60 * 60;
const FETCH_LIMIT: Duration = Duration::from_secs(5);
/// How long to do without a server that has kept somebody waiting for nothing.
const FETCH_PAUSE: u64 = 10 * 60;

/// What Claude Code tells about an event.
#[derive(Debug, Deserialize)]
struct Event {
    hook_event_name: String,
    cwd: PathBuf,
    session_id: Option<String>,
    /// Why a session starts.
    source: Option<String>,
    /// Of the worktree that is wanted.
    name: Option<String>,
    worktree_path: Option<PathBuf>,
    /// Of the subagent that the event is about.
    agent_id: Option<String>,
    agent_transcript_path: Option<PathBuf>,
    /// What goes on in the background, for all agents of the session together.
    #[serde(default)]
    background_tasks: Value,
}

/// Deals with an event. Returns what to print.
pub fn handle(input: &str) -> Result<String> {
    let event: Event = serde_json::from_str(input)
        .context("this command is for the hooks of Claude Code; to set them up: agentree init")?;
    let describe = |context: String| {
        let output = json!({ "hookEventName": event.hook_event_name, "additionalContext": context });
        json!({ "hookSpecificOutput": output }).to_string()
    };
    match event.hook_event_name.as_str() {
        "WorktreeCreate" => create(&event),
        "WorktreeRemove" => remove(&event),
        "SessionStart" => {
            let slot = enter(&event)?;
            set_variables()?;
            Ok(slot.map(|slot| introduce(&slot)).or_else(|| way_back(&event)).unwrap_or_default())
        }
        "SubagentStart" | "PostToolUse" => {
            let Some(slot) = enter(&event)? else { return Ok(String::new()) };
            let mut context = introduce(&slot);
            let is_own = |agent: Agent| agent.id.is_some() && agent.id == event.agent_id;
            if slot.lease.and_then(|lease| lease.agent).is_some_and(is_own) {
                let (pool, settings) = open(&event.cwd)?;
                if is_out_of_reach(&pool, &settings, &slot.path) {
                    context.push_str(
                        "If your commands run in a sandbox, they can neither write files nor commit in this checkout, \
                         but your tools for files can. Tell the user that subagents can work in a sandbox if \
                         agentree.toml has this line: dir = \".claude/worktrees\"\n",
                    );
                }
            }
            Ok(describe(context))
        }
        "SubagentStop" => leave(&event).map(|()| String::new()),
        _ => Ok(String::new()),
    }
}

/// Makes the worktree that Claude Code asks for, and returns its path.
fn create(event: &Event) -> Result<String> {
    let name = event.name.as_deref().context("the event does not say how to call the worktree")?;
    let (pool, settings) = open(&event.cwd)?;
    if let Some(place) = settings.place_of(has_other_hook) {
        // All hooks run at the same time, and Claude Code takes the worktree of the one that succeeds.
        bail!("{} has another hook that makes worktrees, so agentree makes none", place.display());
    }
    // Whoever worked there may have switched to another branch.
    let own = pool.given_to(name);
    if own.is_none()
        && let Some(path) = made_earlier(&pool, name)
    {
        let given = pool.adopt(&path, agents::current())?;
        return Ok(format!("{}\n", given.slot.path.display()));
    }
    // Claude Code would give it this name, too.
    let other = format!("worktree-{name}");
    let name = if own.is_none() && pool.is_elsewhere(name) { &other } else { name };
    let base = if own.is_some() || pool.has_branch(name) {
        Base::default()
    } else if let Some(commit) = pull_request(&pool, name)? {
        Base { from: Some(commit), note: None }
    } else {
        base(&pool, &settings)?
    };
    let given = pool.acquire(&Wish {
        name,
        slot: own.as_ref().map(|slot| &*slot.id),
        from: base.from.as_deref(),
        holder: agents::current(),
        agent: Some(Agent::default()),
        note: base.note,
        ..Wish::default()
    })?;
    Ok(format!("{}\n", given.slot.path.display()))
}

/// The worktree of a name that Claude Code has made itself, when it did not ask us yet.
fn made_earlier(pool: &Pool, name: &str) -> Option<PathBuf> {
    let path = pool.repo.main.join(PLACE).join(name.replace('/', "+"));
    let found = Repo::find(&path).ok()?;
    let is_ours = || state::containing(&path).is_some_and(|(_, slot)| !slot.adopted);
    (found.here == path && found.common == pool.repo.common && !is_ours()).then_some(found.here)
}

/// Gives the worktree back that Claude Code does not need any more. If that fails, it stays, and the user learns why.
fn remove(event: &Event) -> Result<String> {
    let path = event.worktree_path.as_deref().context("the event does not say which worktree to remove")?;
    let Some((_, slot)) = state::containing(path).filter(|(_, slot)| slot.phase == Phase::Ready) else {
        return Ok(String::new());
    };
    let (pool, _) = open(path)?;
    let start = Instant::now();
    loop {
        match pool.release(&slot.id, Request::Own) {
            // All hooks run at the same time, and what others have started there is gone in a moment.
            Err(_) if start.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(100)),
            released => return Ok(ui::released(&pool, &released?)),
        }
    }
}

/// The checkout that an agent has started in, ready for use. `None` if it is not in one.
fn enter(event: &Event) -> Result<Option<Slot>> {
    if let Some((store, slot)) = pool::containing(&event.cwd)? {
        let arrive = |id: &str| store.change(id, |slot| arrive(event, slot));
        // First, so that nobody takes it back while we look at it.
        let Some(slot) = arrive(&slot.id)? else {
            // Somebody may be repeating the preparation, which can take minutes.
            return Ok(store.load(&slot.id).filter(|slot| slot.phase == Phase::Ready));
        };
        let given = match slot.phase {
            // With problems, much more would be done again than what has to do with containers.
            Phase::Ready
                if slot.left.is_none()
                    && ports::are_ours(slot.base_port, &store.file(&slot.id))
                    && !(slot.problems.is_empty() && compose::should_ask_again(&slot)) =>
            {
                return Ok(Some(slot));
            }
            // The session may go on after the checkout was given up with work in it.
            Phase::Ready | Phase::Kept => {
                let (name, holder) = (slot.name(), agents::current());
                let wish = Wish { name, slot: Some(&slot.id), holder, ..Wish::default() };
                open(&event.cwd)?.0.acquire(&wish)?
            }
            // Or after it was given back, and nobody else has it yet.
            Phase::Free => open(&event.cwd)?.0.adopt(&slot.path, agents::current())?,
            Phase::Chosen | Phase::Changing | Phase::Trash => return Ok(None),
        };
        let slot = with_notes(given);
        return Ok(arrive(&slot.id)?.map(|current| Slot { notes: slot.notes, ..current }));
    }
    let Ok((pool, settings)) = open(&event.cwd) else {
        return Ok(None);
    };
    // Claude Code makes some worktrees itself and prepares nothing in them. Others may be as they are for a reason.
    let is_in_place = pool.repo.here.parent().is_some_and(|dir| dir.ends_with(PLACE));
    if !is_in_place || settings.place_of(has_other_hook).is_some() {
        return Ok(None);
    }
    pool.adopt(&pool.repo.here, agents::current()).map(|given| Some(given.slot))
}

/// A checkout together with what there was to say when it was given out.
fn with_notes(given: Given) -> Slot {
    let Given { mut slot, report, .. } = given;
    for note in report.notes {
        if !slot.notes.contains(&note) {
            slot.notes.push(note);
        }
    }
    slot
}

/// What to tell a session that goes on somewhere else because its checkout was given back, as long as no other branch has
/// got that one.
fn way_back(event: &Event) -> Option<String> {
    let session = event.session_id.as_ref().filter(|_| event.source.as_deref() == Some("resume"))?;
    let slots = Pool::open(&event.cwd).ok()?.store.all();
    let is_its_own = |last: &&Lease| last.agent.as_ref().is_some_and(|agent| agent.id.as_ref() == Some(session));
    let name = &slots.iter().filter_map(|slot| slot.last.as_ref()).find(is_its_own)?.name;
    Some(format!(
        "The checkout for {name}, in which this session has worked, was given back. To go on in one instead of here: \
         agentree new {}\n",
        quoted(name)
    ))
}

/// Writes down that an agent works in a checkout.
fn arrive(event: &Event, slot: &mut Slot) {
    slot.used = now();
    if let Some(agent) = slot.agent() {
        let is_session = event.agent_id.is_none();
        let id = event.agent_id.clone().or(event.session_id.clone());
        // Those who come later, such as subagents that have no checkout of their own, are guests. But after `/clear`, a
        // session has another id.
        if agent.id.is_none() || agent.id == id || agent.is_session && is_session {
            *agent = Agent { id, is_session, stop: None };
        }
    }
    pool::seat(slot, agents::current());
}

/// Writes down that a subagent has stopped in the checkout that was made for it. A message may tell it to go on, so the
/// checkout is not given back before some time has passed.
fn leave(event: &Event) -> Result<()> {
    let Some((store, slot)) = state::containing(&event.cwd).filter(|_| event.agent_id.is_some()) else {
        return Ok(());
    };
    let stop = if is_waiting(event) { None } else { event.agent_transcript_path.as_deref().and_then(Stop::new) };
    let change = |slot: &mut Slot| {
        if let Some(agent) = slot.agent().filter(|agent| agent.id == event.agent_id) {
            agent.stop = stop;
            slot.used = now();
        }
    };
    store.change(&slot.id, change).map(drop)
}

/// Whether a subagent that stops still needs its checkout, because something goes on that it has started in the background,
/// or that others have started for it.
fn is_waiting(event: &Event) -> bool {
    // The list is for the whole session. If the subagent itself is in it, it runs in the background, and Claude Code wakes
    // it when something ends that it has started. Otherwise nobody wakes it, and its commands end with it. Then only other
    // subagents count, because they go on and may work in its checkout.
    // Of these, every subagent counts that this one has started, directly or through others. Claude Code writes that down
    // beside each conversation, but does not document it. So whatever has its id in the conversation counts as well:
    // whoever starts something is told its id. After `agent-`, it is the name of a branch instead, which anybody may have
    // seen.
    let tasks = event.background_tasks.as_array().map(Vec::as_slice).unwrap_or_default();
    let is_own = |task: &Value| task["id"].as_str() == event.agent_id.as_deref();
    let is_in_background = tasks.iter().any(is_own);
    let others = tasks.iter().filter(|task| !is_own(task) && (is_in_background || task["type"] == "subagent"));
    let others: Vec<&str> = others.filter_map(|task| task["id"].as_str()).collect();
    let Some(conversation) = event.agent_transcript_path.as_ref().filter(|_| !others.is_empty()) else { return false };
    let parent = |id: &str| {
        let about = fs::read(conversation.with_file_name(format!("agent-{id}.meta.json"))).ok()?;
        Some(serde_json::from_slice::<Value>(&about).ok()?["parentAgentId"].as_str()?.to_owned())
    };
    // Nobody has that many above him, unless they are in a circle.
    let ancestors = |id: &str| std::iter::successors(parent(id), |id| parent(id)).take(100);
    if others.iter().any(|id| ancestors(id).any(|id| Some(id) == event.agent_id)) {
        return true;
    }
    let Ok(file) = File::open(conversation) else { return false };
    let is_told = |line: &[u8], id: &str| memmem::find_iter(line, id).any(|at| !line[..at].ends_with(b"agent-"));
    let mut lines = BufReader::new(file).split(b'\n').map_while(Result::ok);
    lines.any(|line| others.iter().any(|id| is_told(&line, id)))
}

/// Opens the repository for a hook, together with the settings of the session.
fn open(dir: &Path) -> Result<(Pool, Settings)> {
    let mut pool = Pool::open(dir)?;
    let settings = Settings::new(&pool.repo.main, dir);
    // The session may go on in a checkout whose own settings demand a sandbox.
    pool.repo.runs_code =
        if settings.may_have_sandbox() { |_| false } else { |top| !Settings::of(top).may_have_sandbox() };
    Ok((pool, settings))
}

/// Whether commands of a subagent that has a worktree in a directory may be unable to write there. The sandbox makes an
/// exception for such a worktree only where Claude Code itself would have made it.
fn is_out_of_reach(pool: &Pool, settings: &Settings, dir: &Path) -> bool {
    settings.may_have_sandbox() && !dir.starts_with(pool.repo.main.join(PLACE))
}

/// Where a new worktree starts.
#[derive(Default)]
struct Base {
    from: Option<String>,
    /// Set if the remote repository may have something newer.
    note: Option<String>,
}

/// Follows the setting `worktree.baseRef` of Claude Code.
fn base(pool: &Pool, settings: &Settings) -> Result<Base> {
    let Some(remote) = base_name(pool, settings) else {
        return Ok(Base { from: commit_of_session(pool), note: None });
    };
    let branch = remote.strip_prefix("origin/").unwrap_or(&remote);
    let note = refresh(pool, branch)?.map(|age| {
        format!(
            "this branch starts from {remote} as it was {} ago, because git fetch has failed; to catch up: git pull \
             origin {}",
            ui::duration(Duration::from_secs(age)),
            quoted(branch)
        )
    });
    Ok(Base { from: Some(remote), note })
}

/// Fetches a branch of `origin` if nothing was fetched for a day. Returns the age of what we have if that is not
/// possible.
fn refresh(pool: &Pool, branch: &str) -> Result<Option<u64>> {
    // Subagents are often started together. Only the first one has to ask.
    let _lock = pool.store.lock_fetching()?;
    // The second one is as old as the clone. A fetch in another checkout changes only the last one, and only if there
    // was something new.
    let records = ["FETCH_HEAD", "refs/remotes/origin/HEAD", &format!("refs/remotes/origin/{branch}")];
    let records = records.map(|name| pool.repo.common.join(name));
    let Some(fetched) = records.iter().filter_map(|path| fsx::meta(path).ok()).map(|meta| meta.mtime).max() else {
        return Ok(None);
    };
    let age = now().saturating_sub(u64::try_from(fetched / 1_000_000_000).unwrap_or(0));
    if age <= FETCH_AFTER {
        return Ok(None);
    }
    let failure = pool.repo.state_dir().join("fetch-failed");
    let last: Option<u64> = fs::read_to_string(&failure).ok().and_then(|text| text.parse().ok());
    if last.is_none_or(|last| now().abs_diff(last) > FETCH_PAUSE) {
        let start = Instant::now();
        if git::fetch(&pool.repo.main, &["--no-tags", "origin", branch], FETCH_LIMIT).is_ok() {
            return Ok(None);
        }
        // Git empties this file first, even if it cannot reach anybody.
        let _ = fsx::set_mtime(&records[0], fetched);
        if start.elapsed() > Duration::from_secs(1) {
            let _ = fs::write(&failure, now().to_string());
        }
    }
    Ok(Some(age))
}

/// The commit of the checkout in which the session was started. When the session itself moves to a worktree, Claude
/// Code says that it is in the main checkout.
fn commit_of_session(pool: &Pool) -> Option<String> {
    let start = Repo::find(&settings::start_dir()?).ok()?;
    let is_hidden = pool.repo.here == pool.repo.main && start.common == pool.repo.common;
    if is_hidden { git::commit_of(&start.here, "HEAD").ok() } else { None }
}

/// For `claude --worktree '#12'`, the hook only gets the name `pr-12`. Fetches the commit that is meant. A branch could
/// have such a name as well, but it is worse to take something else for the work of a colleague.
fn pull_request(pool: &Pool, name: &str) -> Result<Option<String>> {
    let is_number = |text: &&str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let Some(number) = name.strip_prefix("pr-").filter(is_number) else {
        return Ok(None);
    };
    let main = &pool.repo.main;
    let names = [format!("refs/pull/{number}/head"), format!("refs/merge-requests/{number}/head")];
    let limit = Duration::from_secs(60);
    let fetched = git::list_remote(main, &["origin", &names[0], &names[1]], limit).and_then(|listed| {
        let mut found = listed.lines().filter_map(|line| line.split_once('\t'));
        let (commit, reference) = found.next().context("there is none in origin")?;
        ensure!(found.all(|(other, _)| other == commit), "origin has two of this number at different commits");
        git::fetch(main, &["--no-tags", "origin", reference], limit)?;
        Ok(commit.to_owned())
    });
    let help = format!(
        "To fetch it yourself: git fetch <repository> {}:{name}\nFor a new branch of this name: agentree new {name}",
        names[0]
    );
    fetched.map(Some).map_err(|error| anyhow!("cannot get pull request {number}: {error:#}\n{help}"))
}

/// What an agent has to know about its checkout.
fn introduce(slot: &Slot) -> String {
    let mut context = ui::context(slot);
    let setting = std::env::var("CLAUDE_CODE_USE_POWERSHELL_TOOL");
    if setting.map_or(cfg!(windows), |value| !["", "0", "false"].contains(&&*value)) {
        context.push_str(
            "Commands in PowerShell do not get the variables of this checkout by themselves. Begin each of them with: \
             agentree env --powershell | Out-String | Invoke-Expression;\n",
        );
    }
    context
}

/// Makes the commands that the agent runs in Bash get the variables of the checkout in which they run. Subagents use
/// the same file but may work in other checkouts, so it cannot contain the variables themselves.
fn set_variables() -> Result<()> {
    use std::io::Write;
    let Some(path) = std::env::var_os("CLAUDE_ENV_FILE").filter(|path| !path.is_empty()) else {
        return Ok(());
    };
    let text = format!("eval \"$('{}' env)\"\n", program()?.display().to_string().replace('\'', "'\\''"));
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(text.as_bytes()).with_context(|| format!("cannot write to {}", Path::new(&path).display()))
}

/// How to call us from elsewhere. Prefers the place in `PATH`, which stays the same after an update.
fn program() -> Result<PathBuf> {
    let own = std::env::current_exe().context("cannot find the agentree program")?;
    let is_us = |path: &PathBuf| fs::canonicalize(path).ok() == fs::canonicalize(&own).ok();
    Ok(deps::find_program("agentree").filter(is_us).unwrap_or(own))
}

/// Like [`program`], but for a longer time. Version managers have a directory for each version, and a small program in
/// `PATH` that starts the right one.
fn lasting_program() -> Result<PathBuf> {
    let program = program()?;
    let starts_us = |path: &PathBuf| {
        // On Windows, Claude Code cannot start scripts.
        let is_program = path.extension().unwrap_or_default() == std::env::consts::EXE_EXTENSION;
        let output = is_program.then(|| Command::new(path).arg("--version").stdin(Stdio::null()).output());
        output.and_then(Result::ok).is_some_and(|output| String::from_utf8_lossy(&output.stdout).contains(VERSION))
    };
    let is_fixed = !program.to_string_lossy().contains(VERSION);
    let other = if is_fixed { None } else { deps::find_program("agentree").filter(starts_us) };
    Ok(other.unwrap_or(program))
}

/// Whether a hook is ours. Somebody may have given the program another name.
fn is_ours(hook: &Value) -> bool {
    let name = hook["command"].as_str().map(Path::new).and_then(Path::file_stem);
    let own = std::env::current_exe().unwrap_or_default();
    name.is_some_and(|name| name == "agentree" || Some(name) == own.file_stem()) && hook["args"] == json!(["hook"])
}

/// Whether settings contain a hook that makes worktrees and is not ours.
fn has_other_hook(settings: &Value) -> bool {
    let groups = settings["hooks"]["WorktreeCreate"].as_array().into_iter().flatten();
    groups.filter_map(|group| group["hooks"].as_array()).flatten().any(|hook| !is_ours(hook))
}

/// Adds our hooks to settings, or takes them out. Returns whether there were any before.
fn change(settings: &mut Map<String, Value>, program: Option<&str>) -> Result<bool> {
    let mut had_ours = false;
    let events = settings.entry("hooks").or_insert_with(|| json!({}));
    let events = events.as_object_mut().context("\"hooks\" is not an object")?;
    for (event, matcher) in EVENTS {
        let groups = events.entry(event).or_insert_with(|| json!([]));
        let groups = groups.as_array_mut().with_context(|| format!("\"{event}\" is not a list"))?;
        groups.retain_mut(|group| {
            // Somebody may have added a hook of their own next to ours.
            let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else { return true };
            let count = hooks.len();
            hooks.retain(|hook| !is_ours(hook));
            had_ours |= hooks.len() < count;
            hooks.len() == count || !hooks.is_empty()
        });
        if let Some(program) = program {
            let mut group = json!({ "hooks": [{ "type": "command", "command": program, "args": ["hook"] }] });
            if let Some(matcher) = matcher {
                group["matcher"] = json!(matcher);
            }
            groups.push(group);
        }
        if groups.is_empty() {
            events.shift_remove(event);
        }
    }
    if events.is_empty() {
        settings.shift_remove("hooks");
    }
    Ok(had_ours)
}

/// Writes JSON with the indentation that `old` has.
fn format_like(old: &str, value: &Map<String, Value>) -> Result<Vec<u8>> {
    let indent = old.lines().find_map(|line| {
        let width = line.len() - line.trim_start().len();
        (width > 0 && line.trim_start().starts_with('"')).then(|| &line[..width])
    });
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.unwrap_or("  ").as_bytes());
    value.serialize(&mut serde_json::Serializer::with_formatter(&mut out, formatter))?;
    out.push(b'\n');
    Ok(out)
}

/// Writes a file with settings. It may be a link to a place where somebody keeps the settings of all their machines,
/// and it may be hidden from other users.
fn save(path: &Path, text: &[u8]) -> Result<()> {
    let Ok(real) = fs::canonicalize(path) else {
        ensure!(!fsx::exists(path), "{} is a link that leads nowhere", path.display());
        return fsx::write_atomic(path, text);
    };
    let meta = fsx::meta(&real).with_context(|| format!("cannot read {}", real.display()))?;
    fsx::replace(&real, None, text, &meta)
}

/// Changes our hooks in a file with settings. A copy of the file gets them only if it had some. Returns whether
/// anything was to be done.
fn update(path: &Path, program: Option<&str>, is_copy: bool) -> Result<bool> {
    let old = match settings::read_text(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut new: Map<String, Value> = if old.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(&old).with_context(|| format!("{} is not valid JSON; correct it first", path.display()))?
    };
    let had_ours = change(&mut new, program).with_context(|| format!("in {}", path.display()))?;
    if !had_ours && (is_copy || program.is_none()) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    save(path, &format_like(&old, &new)?).map(|()| true)
}

/// Tells Claude Code to ask us for worktrees, in one repository or in all of them. Returns what to say.
pub fn install(pool: &Pool, is_global: bool, is_removal: bool) -> Result<String> {
    let main = &pool.repo.main;
    let name = PathBuf::from(".claude/settings.local.json");
    let path = if is_global {
        settings::user_dir().context("there is no home directory")?.join("settings.json")
    } else {
        main.join(&name)
    };
    let program = lasting_program()?;
    let program = program.to_str().context("the path of the agentree program is not valid text")?;
    let settings = Settings::new(main, main);
    if !is_removal && let Some(place) = settings.place_of(has_other_hook) {
        bail!(
            "{} already has a hook for WorktreeCreate, and Claude Code would run both.\n\
             Remove it there, then try again: agentree init",
            place.display()
        );
    }
    let program = (!is_removal).then_some(program);
    let mut changed = Vec::new();
    if update(&path, program, false)? {
        changed.push(path.clone());
    }
    // A free checkout gets a new copy before somebody works there. What is behind a link is not a copy.
    let is_copied = |slot: &Slot| {
        let is_file = || fsx::meta(&slot.path.join(&name)).is_ok_and(|meta| meta.kind == Kind::File);
        matches!(slot.phase, Phase::Ready | Phase::Kept) && fsx::is_within(&slot.path, &name) && is_file()
    };
    for slot in pool.slots().iter().filter(|slot| !is_global && is_copied(slot)) {
        let copy = slot.path.join(&name);
        if update(&copy, program, true)? {
            changed.push(copy);
        }
    }
    ensure!(!changed.is_empty(), "{} has no hooks of agentree, so there is nothing to remove", path.display());
    let changed: String = changed.iter().map(|path| format!("  changed {}\n", path.display())).collect();
    let where_ = if is_global { "all repositories".to_owned() } else { main.display().to_string() };
    let Some(program) = program else {
        return Ok(format!("Claude Code makes worktrees itself again in {where_}.\n{changed}"));
    };
    let is_shown = !is_global && git::ignored_among(main, std::slice::from_ref(&name))?.is_empty();
    let note = is_shown.then(|| pool.repo.exclude(&[name])).flatten();
    let start = match (base_name(pool, &settings), git::git_dir(main).and_then(|dir| git::head(&dir))) {
        (Some(remote), _) => format!(
            "from {remote}, as before; to start from your current commit, set worktree.baseRef to \"head\" there"
        ),
        (None, Ok(Head::Branch(branch))) => format!("from the commit that is checked out, now {branch}"),
        (None, _) => "from the commit that is checked out".into(),
    };
    let mut said = format!(
        "Claude Code gets its worktrees from agentree in {where_}: claude --worktree, and subagents with isolation.\n\
         {changed}  branches start {start}\n  to undo: agentree init --remove{}\n",
        if is_global { " --global" } else { "" }
    );
    said.extend(note.map(|note| format!("  {note}\n")));
    if program.contains(VERSION) {
        said.push_str(&format!("  after an update of agentree, run this again: {program} belongs to this version\n"));
    }
    if is_out_of_reach(pool, &settings, &pool.root) {
        said.push_str(
            "  if commands run in a sandbox, subagents with isolation can write only below .claude/worktrees; to have \
             their checkouts there, add to agentree.toml: dir = \".claude/worktrees\"\n",
        );
    }
    Ok(said)
}

/// The remote branch from which Claude Code starts new ones, if it does.
fn base_name(pool: &Pool, settings: &Settings) -> Option<String> {
    if settings.get("/worktree/baseRef").is_some_and(|choice| choice == "head") {
        return None;
    }
    run(&pool.repo.main, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(text: &str) -> Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn other_settings_and_hooks_stay_in_their_order() {
        let old = "{\n    \"z\": 1,\n    \"hooks\": {\n        \"Stop\": []\n    },\n    \"a\": 2\n}\n";
        let mut settings = object(old);
        change(&mut settings, Some("/bin/agentree")).unwrap();
        assert_eq!(settings["hooks"].as_object().unwrap().len(), EVENTS.len() + 1);
        change(&mut settings, None).unwrap();
        let text = String::from_utf8(format_like(old, &settings).unwrap()).unwrap();
        assert_eq!(text, old);
    }

    #[test]
    fn adding_hooks_twice_replaces_them() {
        let mut settings = Map::new();
        change(&mut settings, Some("/old/agentree")).unwrap();
        change(&mut settings, Some(r"C:/new/agentree.exe")).unwrap();
        let entries = settings["hooks"]["WorktreeCreate"].as_array().unwrap();
        assert_eq!((entries.len(), &entries[0]["hooks"][0]["command"]), (1, &json!("C:/new/agentree.exe")));
    }

    #[test]
    fn hooks_of_others_are_not_ours() {
        assert!(!is_ours(&json!({ "type": "command", "command": "/x/agentree-old", "args": ["hook"] })));
    }

    #[test]
    fn a_hook_of_somebody_else_in_the_same_group_stays() {
        let mut settings = Map::new();
        change(&mut settings, Some("/bin/agentree")).unwrap();
        let theirs = json!({ "type": "command", "command": "./check.sh" });
        settings["hooks"]["SessionStart"][0]["hooks"].as_array_mut().unwrap().push(theirs.clone());
        change(&mut settings, Some("/bin/agentree")).unwrap();
        assert_eq!(settings["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        change(&mut settings, None).unwrap();
        assert_eq!(Value::Object(settings), json!({ "hooks": { "SessionStart": [{ "hooks": [theirs] }] } }));
    }

    /// Whether the subagent `A` waits if it stops while these tasks go on, each with its type and id. Its conversation says
    /// `told`, and `files` are beside it.
    fn waits(told: &str, tasks: &[(&str, &str)], files: &[(&str, &str)]) -> bool {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files.iter().chain([&("agent-A.jsonl", told)]) {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let tasks: Vec<Value> = tasks.iter().map(|(kind, id)| json!({ "type": kind, "id": id })).collect();
        let mut event = json!({ "hook_event_name": "SubagentStop", "cwd": dir.path(), "agent_id": "A" });
        (event["agent_transcript_path"], event["background_tasks"]) =
            (json!(dir.path().join("agent-A.jsonl")), json!(tasks));
        is_waiting(&serde_json::from_value(event).unwrap())
    }

    const BOTH: [(&str, &str); 2] = [("subagent", "A"), ("subagent", "B")];

    #[test]
    fn a_subagent_waits_for_those_that_its_helpers_have_started() {
        let files =
            [("agent-B.meta.json", r#"{"parentAgentId": "F"}"#), ("agent-F.meta.json", r#"{"parentAgentId": "A"}"#)];
        assert_eq!((waits("", &BOTH, &files), waits("", &BOTH, &files[..1])), (true, false));
    }

    /// Checks that such files make no difference: whoever has started something is told its id.
    fn assert_that_the_conversation_decides(files: &[(&str, &str)]) {
        assert_eq!(["B", "C"].map(|told| waits(told, &BOTH, files)), [true, false], "{files:?}");
    }

    #[test]
    fn the_conversation_decides_if_there_is_no_file_about_a_subagent() {
        assert_that_the_conversation_decides(&[]);
    }

    #[test]
    fn the_conversation_decides_if_the_file_about_a_subagent_cannot_be_read() {
        assert_that_the_conversation_decides(&[("agent-B.meta.json/is a directory", "")]);
    }

    #[test]
    fn the_conversation_decides_if_the_file_about_a_subagent_has_another_shape() {
        for text in ["", "A", "[]", "{}", r#"{"parentAgentId": ["A"]}"#] {
            assert_that_the_conversation_decides(&[("agent-B.meta.json", text)]);
        }
    }

    #[test]
    fn the_conversation_decides_if_subagents_seem_to_have_started_each_other() {
        let files =
            [("agent-B.meta.json", r#"{"parentAgentId": "F"}"#), ("agent-F.meta.json", r#"{"parentAgentId": "B"}"#)];
        assert_that_the_conversation_decides(&files);
    }

    /// It is not in the list itself, and its commands end with it.
    #[test]
    fn a_subagent_in_the_foreground_waits_only_for_other_subagents() {
        let waits_for = |kind| [&[][..], &BOTH[..1]].map(|own| waits("B", &[own, &[(kind, "B")]].concat(), &[]));
        assert_eq!((waits_for("shell"), waits_for("subagent")), ([false, true], [true, true]));
    }

    #[test]
    fn a_subagent_does_not_wait_for_another_one_whose_branch_it_has_seen() {
        assert_eq!(["agent-B", "agent-B B"].map(|told| waits(told, &BOTH, &[])), [false, true]);
    }

    #[test]
    fn removing_from_settings_without_hooks_changes_nothing() {
        let mut settings = object(r#"{"model": "x"}"#);
        change(&mut settings, None).unwrap();
        assert_eq!(settings, object(r#"{"model": "x"}"#));
    }
}
