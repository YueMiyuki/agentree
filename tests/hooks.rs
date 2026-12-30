//! What Claude Code gets from agentree.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, line, link, read, say, write};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SERVER: (&str, &str) = ("package.json", r#"{"scripts": {"dev": "next dev"}}"#);

/// The path that agentree returns for a new worktree.
fn create(lab: &Lab, name: &str) -> PathBuf {
    PathBuf::from(lab.hook("WorktreeCreate", &lab.main, &[("name", name)]).trim_end())
}

/// A repository that is a clone of another one, which is returned as well.
fn with_origin() -> (Lab, PathBuf) {
    let lab = Lab::new(&[("a.txt", "1\n")]);
    let origin = lab.root().join("origin.git");
    lab.git(&["clone", "-q", "--bare", ".", origin.to_str().unwrap()]);
    lab.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    lab.git(&["fetch", "-q", "origin"]);
    lab.git(&["remote", "set-head", "origin", "main"]);
    (lab, origin)
}

#[test]
fn a_worktree_has_a_branch_of_the_name_that_was_asked_for() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = create(&lab, "bold-oak-a3f2");
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "bold-oak-a3f2");
}

#[test]
fn asking_twice_gives_the_same_worktree() {
    let lab = Lab::new(&[("a.txt", "")]);
    assert_eq!(create(&lab, "x"), create(&lab, "x"));
}

#[test]
fn the_branch_of_the_main_checkout_is_not_taken_away() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = create(&lab, "main");
    assert_eq!(lab.git_in(&top, &["branch", "--show-current"]), "worktree-main");
}

#[test]
fn branches_start_from_the_remote_default_branch() {
    let (lab, _) = with_origin();
    write(&lab.main, &[("a.txt", "2\n")]);
    lab.commit("not pushed");
    assert_eq!(read(create(&lab, "x").join("a.txt")), "1\n");
}

#[test]
fn a_setting_makes_branches_start_from_the_current_commit() {
    let (lab, _) = with_origin();
    write(&lab.main, &[("a.txt", "2\n"), (".claude/settings.json", r#"{"worktree": {"baseRef": "head"}}"#)]);
    lab.commit("not pushed");
    assert_eq!(read(create(&lab, "x").join("a.txt")), "2\n");
}

/// Claude Code reports the main checkout as the place of such an event.
#[test]
fn a_worktree_for_a_session_in_a_checkout_starts_from_the_commit_there() {
    let lab = Lab::new(&[("a.txt", "1\n")]);
    let start = lab.checkout("feature");
    write(&start, &[("a.txt", "2\n")]);
    lab.commit_in(&start, "only here");
    let event = json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "part" });
    let said = lab.hook_with(&event, &[("CLAUDE_PROJECT_DIR", &start)]);
    assert_eq!(read(Path::new(said.out.trim_end()).join("a.txt")), "2\n");
}

#[test]
fn a_name_that_is_a_directory_as_well_does_not_change_where_a_worktree_starts() {
    let (lab, _) = with_origin();
    let start = lab.checkout("feature");
    write(&start, &[("a.txt", "2\n"), ("docs/b.txt", "")]);
    lab.commit_in(&start, "only here");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &start);
    let event = json!({ "hook_event_name": "WorktreeCreate", "cwd": start, "name": "docs" });
    let said = common::tell(command.arg("hook"), &event);
    assert_eq!(read(Path::new(said.out.trim_end()).join("a.txt")), "1\n");
}

/// Makes a commit with a line in a file, and stores it in another repository under a name such as `refs/pull/12/head`.
fn propose(lab: &Lab, origin: &Path, name: &str, line: &str) {
    lab.git(&["switch", "-q", "-c", "of-somebody"]);
    write(&lab.main, &[("a.txt", line)]);
    lab.commit("their work");
    lab.git(&["push", "-q", origin.to_str().unwrap(), &format!("HEAD:{name}")]);
    lab.git(&["switch", "-q", "main"]);
    lab.git(&["branch", "-q", "-D", "of-somebody"]);
}

#[test]
fn a_pull_request_is_fetched() {
    let (lab, origin) = with_origin();
    propose(&lab, &origin, "refs/pull/12/head", "theirs\n");
    assert_eq!(read(create(&lab, "pr-12").join("a.txt")), "theirs\n");
}

/// Somebody would take the main branch for the work of a colleague.
#[test]
fn a_pull_request_that_is_not_there_gives_no_worktree() {
    let (lab, origin) = with_origin();
    propose(&lab, &origin, "refs/pull/14/head", "one\n");
    propose(&lab, &origin, "refs/merge-requests/14/head", "another\n");
    let ask =
        |name: &str| lab.hook_with(&json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": name }), &[]);
    for (name, reason) in [("pr-13", "there is none in origin"), ("pr-14", "at different commits")] {
        let said = ask(name);
        assert!(said.code != 0 && said.err.contains(reason), "{said:?}");
        assert!(said.err.contains(&format!("agentree new {name}")), "{said:?}");
    }
    assert_eq!(lab.slots().len(), 0);
    let top = lab.checkout("pr-13");
    assert_eq!(ask("pr-13").out.trim_end(), top.to_str().unwrap());
}

/// Claude Code finds it there under the same name when it makes worktrees itself.
#[test]
fn a_worktree_that_claude_code_has_made_earlier_is_found_by_its_name() {
    let lab = Lab::new(&[("a.txt", "1\n"), (".gitignore", ".claude\n")]);
    let earlier = lab.main.join(".claude/worktrees/x+y");
    lab.git(&["worktree", "add", "-q", "-b", "worktree-x+y", earlier.to_str().unwrap()]);
    write(&earlier, &[("a.txt", "2\n")]);
    assert_eq!(create(&lab, "x/y"), earlier);
    assert_eq!(read(earlier.join("a.txt")), "2\n");
}

#[test]
fn a_free_checkout_is_not_taken_for_a_worktree_of_claude_code() {
    let config = "dir = \".claude/worktrees\"\nreuse-paths = true\n";
    let lab = Lab::new(&[("agentree.toml", config), (".gitignore", ".claude\n")]);
    lab.checkout("x");
    lab.agentree(&["rm", "x"]);
    assert_eq!(lab.git_in(&create(&lab, "shop-1"), &["branch", "--show-current"]), "shop-1");
}

/// As if nothing had been fetched for two days.
fn wait_two_days(lab: &Lab) {
    let then = std::time::SystemTime::now() - 2 * std::time::Duration::from_secs(24 * 60 * 60);
    for name in ["FETCH_HEAD", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"] {
        let file = std::fs::File::options().append(true).open(lab.main.join(".git").join(name)).unwrap();
        file.set_modified(then).unwrap();
    }
}

/// Somebody else adds a commit to another repository.
fn push_new_work(lab: &Lab, origin: &Path) {
    let other = lab.root().join("other");
    lab.git(&["clone", "-q", origin.to_str().unwrap(), other.to_str().unwrap()]);
    write(&other, &[("a.txt", "new\n")]);
    lab.commit_in(&other, "somebody else's work");
    lab.git_in(&other, &["push", "-q"]);
}

#[test]
fn an_old_clone_is_brought_up_to_date_once_for_all() {
    let (lab, origin) = with_origin();
    push_new_work(&lab, &origin);
    wait_two_days(&lab);
    std::thread::scope(|scope| {
        for name in ["a", "b", "c", "d"] {
            let lab = &lab;
            scope.spawn(move || {
                let top = create(lab, name);
                assert_eq!(read(top.join("a.txt")), "new\n");
                let context = lab.hook("SessionStart", &top, &[]);
                assert!(!context.contains("git fetch has failed"), "{context}");
            });
        }
    });
}

#[test]
fn what_was_fetched_in_a_checkout_counts() {
    let (lab, origin) = with_origin();
    let top = lab.checkout("feature");
    push_new_work(&lab, &origin);
    wait_two_days(&lab);
    lab.git_in(&top, &["pull", "-q", "origin", "main"]);
    std::fs::rename(&origin, lab.root().join("gone")).unwrap();
    let top = create(&lab, "x");
    let context = lab.hook("SessionStart", &top, &[]);
    assert!(read(top.join("a.txt")) == "new\n" && !context.contains("git fetch has failed"), "{context}");
}

#[test]
fn a_server_that_does_not_answer_is_not_asked_again_at_once() {
    let (lab, _) = with_origin();
    let calls = lab.root().join("calls").display().to_string().replace('\\', "/");
    lab.git(&["remote", "set-url", "origin", "git@localhost:shop.git"]);
    lab.git(&["config", "ssh.variant", "ssh"]);
    lab.git(&["config", "core.sshCommand", &format!("echo call >> '{calls}'; sleep 1.1; exit 1 #")]);
    wait_two_days(&lab);
    for name in ["x", "y"] {
        let context = lab.hook("SessionStart", &create(&lab, name), &[]);
        assert!(context.contains("starts from origin/main as it was 2 days ago"), "{context}");
    }
    assert_eq!(read(&calls), "call\n");
}

#[test]
fn a_session_learns_about_its_checkout() {
    let lab = Lab::new(&[SERVER]);
    let context = lab.hook("SessionStart", &create(&lab, "x"), &[]);
    let port = lab.slots()[0]["base_port"].as_u64().unwrap();
    assert!(context.contains(&format!("--port {port}")), "{context}");
}

#[test]
fn a_subagent_learns_about_its_checkout() {
    let lab = Lab::new(&[SERVER]);
    let top = create(&lab, "agent-7f");
    let answer: Value = serde_json::from_str(&lab.hook("SubagentStart", &top, &[("agent_id", "7f")])).unwrap();
    let context = answer["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(context.contains("agent-7f") && context.contains("http://localhost:"), "{context}");
}

#[test]
fn nothing_is_said_in_the_main_checkout_or_elsewhere() {
    let lab = Lab::new(&[SERVER]);
    let said = ["SessionStart", "SubagentStart", "SubagentStop"].map(|event| lab.hook(event, &lab.main, &[]));
    assert_eq!((said, lab.hook("SessionStart", lab.root(), &[])), (Default::default(), String::new()));
}

#[test]
fn commands_of_an_agent_get_the_variables_of_their_checkout() {
    let lab = Lab::new(&[SERVER]);
    let (top, file) = (create(&lab, "x"), lab.root().join("env.sh"));
    // Git for Windows brings this shell, but not always in the search path.
    if cfg!(windows) && lab.command("sh", &top).args(["-c", "true"]).output().is_err() {
        return;
    }
    let input = json!({ "hook_event_name": "SessionStart", "cwd": lab.main });
    assert_eq!(lab.hook_with(&input, &[("CLAUDE_ENV_FILE", &file)]).code, 0);
    let script = format!(". '{}'; echo \"$PORT\"", file.display().to_string().replace('\\', "/"));
    let port = |dir: &Path| say(lab.command("sh", dir).args(["-c", &script])).out;
    let base = lab.slots()[0]["base_port"].as_u64().unwrap();
    assert_eq!((port(&top), port(&lab.main)), (format!("{base}\n"), "\n".into()));
}

#[test]
fn agents_learn_how_powershell_gets_the_variables_of_their_checkout() {
    let lab = Lab::new(&[SERVER]);
    let top = create(&lab, "x");
    for event in ["SessionStart", "SubagentStart"] {
        let input = json!({ "hook_event_name": event, "cwd": top });
        let is_told = |variables: &[(&str, &Path)]| lab.hook_with(&input, variables).out.contains("env --powershell");
        let choice = |value| is_told(&[("CLAUDE_CODE_USE_POWERSHELL_TOOL", Path::new(value))]);
        assert_eq!((choice("1"), choice("0"), is_told(&[])), (true, false, cfg!(windows)), "{event}");
    }
}

/// The checkout of a subagent that has just started in it.
fn start(lab: &Lab, name: &str, id: &str) -> PathBuf {
    let top = create(lab, name);
    lab.hook("SubagentStart", &top, &[("agent_id", id)]);
    top
}

/// The names of the checkouts that somebody has.
fn ready(lab: &Lab) -> Vec<Value> {
    lab.list().iter().filter(|checkout| checkout["state"] == "ready").map(|checkout| checkout["name"].clone()).collect()
}

#[test]
fn the_checkout_of_a_subagent_that_changed_nothing_is_given_back_later() {
    let lab = Lab::new(&[("a.txt", "")]);
    let session = create(&lab, "session");
    lab.hook("SessionStart", &session, &[]);
    // Those of a workflow have names of another kind.
    let tops = [start(&lab, "agent-1", "1"), start(&lab, "wf_5-1", "2")];
    // This one has no checkout of its own.
    lab.hook("SubagentStart", &session, &[("agent_id", "3")]);
    // They may have worked for long.
    lab.an_hour_later();
    for (top, id) in [(&tops[0], "1"), (&tops[1], "2"), (&session, "3")] {
        lab.stop(top, id);
    }
    lab.agentree(&["tidy", lab.main.to_str().unwrap()]);
    assert_eq!(ready(&lab).len(), 3);
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["session"]);
    lab.verify();
}

/// Nobody is told that the checkout is given back.
#[test]
fn commits_that_a_subagent_has_taken_back_stay_in_the_log_of_its_branch() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = start(&lab, "agent-1", "1");
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "work"]);
    lab.git_in(&top, &["reset", "-q", "--hard", "main"]);
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert!(ready(&lab).is_empty());
    assert!(lab.git(&["reflog", "show", "agent-1"]).contains("work"));
}

#[test]
fn files_of_a_setup_command_do_not_look_like_the_result_of_a_subagent() {
    let setup = "setup = [\"git config --file made.local --add made.by setup\"]\n";
    let lab = Lab::new(&[(".gitignore", "*.local\n"), ("agentree.toml", setup)]);
    let top = start(&lab, "agent-1", "1");
    assert!(top.join("made.local").exists());
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert!(ready(&lab).is_empty());
}

#[test]
fn a_subagent_that_goes_on_keeps_its_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    let [told, sent_back] = ["1", "2"].map(|id| start(&lab, &format!("agent-{id}"), id));
    lab.stop(&told, "1");
    lab.hook("SubagentStart", &told, &[("agent_id", "1")]);
    // Another hook may refuse to let a subagent stop. There is no event for that, but its conversation goes on.
    let conversation = lab.stop(&sent_back, "2");
    let mut conversation = std::fs::File::options().append(true).open(conversation).unwrap();
    std::io::Write::write_all(&mut conversation, b"{\"type\": \"user\"}\n").unwrap();
    // The next answer of the model may take long.
    conversation.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1", "agent-2"]);
}

/// Claude Code wakes it when something ends that it has started. The list of what goes on is for the whole session, and
/// whoever has just stopped is still in it.
#[test]
fn a_subagent_that_waits_for_another_one_keeps_its_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    let [waiting, done] = ["1", "2"].map(|id| start(&lab, &format!("agent-{id}"), id));
    // This one has no checkout of its own.
    lab.hook("SubagentStart", &waiting, &[("agent_id", "helper")]);
    let stop = |top: &Path, id: &str, has_started: &str, tasks: &[&str]| {
        let path = lab.root().join(format!("{id}.jsonl"));
        let started = json!({ "agentId": id, "toolUseResult": { "agentId": has_started } });
        std::fs::write(&path, format!("{started}\n{}\n", json!({ "agentId": id }))).unwrap();
        let tasks: Vec<Value> = tasks.iter().map(|id| json!({ "id": id, "type": "subagent" })).collect();
        let mut event = json!({ "hook_event_name": "SubagentStop", "cwd": top, "agent_id": id });
        (event["agent_transcript_path"], event["background_tasks"]) = (json!(path), json!(tasks));
        assert_eq!(lab.hook_with(&event, &[]).code, 0);
    };
    stop(&waiting, "1", "helper", &["1", "2", "helper"]);
    stop(&done, "2", "one that has ended", &["2", "helper"]);
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1"]);
    stop(&waiting, "1", "helper", &["1"]);
    lab.an_hour_later();
    assert!(ready(&lab).is_empty());
}

#[test]
fn a_subagent_gets_back_what_nobody_else_has_yet() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "reuse-paths = true\n")]);
    let top = start(&lab, "agent-1", "1");
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert!(ready(&lab).is_empty());
    let is_back = || {
        let context = lab.hook("SubagentStart", &top, &[("agent_id", "1")]);
        context.contains("for agent-1") && lab.git_in(&top, &["branch", "--show-current"]) == "agent-1"
    };
    assert!(is_back());
    assert_ne!(lab.checkout("another"), top);
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["another"]);
    // The branch is still there if it has a commit.
    assert!(is_back());
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "work"]);
    lab.agentree(&["rm", "agent-1"]);
    assert!(is_back());
}

#[test]
fn the_work_of_a_subagent_stays_where_it_is() {
    let lab = Lab::new(&[(".gitignore", "notes/\n"), ("a.txt", "")]);
    let [edited, committed, noted] = ["1", "2", "3"].map(|id| start(&lab, &format!("agent-{id}"), id));
    write(&edited, &[("a.txt", "work")]);
    write(&committed, &[("a.txt", "work")]);
    lab.commit_in(&committed, "work");
    write(&noted, &[("notes/report.md", "work")]);
    for (top, id) in [(&edited, "1"), (&committed, "2"), (&noted, "3")] {
        lab.stop(top, id);
    }
    lab.an_hour_later();
    assert_eq!([edited.join("a.txt"), committed.join("a.txt"), noted.join("notes/report.md")].map(read), ["work"; 3]);
    assert_eq!(ready(&lab).len(), 3);
    // Nobody looks at it again after each command.
    let (main, trace) = (lab.main.to_str().unwrap(), lab.root().join("trace"));
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    assert_eq!(say(command.args(["tidy", main]).env("GIT_TRACE", &trace)).code, 0);
    assert!(!trace.exists() || !read(&trace).contains("status"), "{}", read(&trace));
}

#[test]
fn nobody_searches_through_a_checkout_in_which_a_subagent_has_committed_something() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = start(&lab, "agent-1", "1");
    lab.git_in(&top, &["commit", "-q", "--allow-empty", "-m", "work"]);
    lab.stop(&top, "1");
    let mut slot = lab.slots().remove(0);
    slot["used"] = 1.into();
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    let trace = lab.root().join("trace");
    let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    assert_eq!(say(command.args(["tidy", lab.main.to_str().unwrap()]).env("GIT_TRACE", &trace)).code, 0);
    let trace = read(trace);
    assert!(trace.contains("rev-parse") && !trace.contains("status"), "{trace}");
    assert_eq!(ready(&lab), ["agent-1"]);
}

/// Another session of Claude Code, which calls agentree.
fn another_session(lab: &Lab, args: &[&str]) -> Command {
    let program = lab.root().join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    if !program.exists() {
        common::copy_program(Path::new(env!("CARGO_BIN_EXE_agentree")), &program);
    }
    let mut command = lab.command(program, &lab.main);
    command.args(args);
    command
}

/// Lets another session, which ends right afterwards, do something with agentree.
fn visit(lab: &Lab, args: &[&str], event: &Value) {
    let said = common::tell(&mut another_session(lab, args), event);
    assert_eq!(said.code, 0, "{}", said.err);
}

#[test]
fn a_checkout_stays_with_its_agent_when_others_come_and_go() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "slots = 1\n")]);
    let process = std::process::id().to_string();
    let process = [("CLAUDE_PID", Path::new(&process))];
    let event = json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "agent-1", "session_id": "s" });
    let top = PathBuf::from(lab.hook_with(&event, &process).out.trim_end());
    let event = json!({ "hook_event_name": "SubagentStart", "cwd": top, "agent_id": "1", "session_id": "s" });
    lab.hook_with(&event, &process);
    let event = json!({ "hook_event_name": "SessionStart", "cwd": top, "session_id": "other" });
    let program = std::path::absolute(env!("CARGO_BIN_EXE_agentree")).unwrap();
    visit(&lab, &["run", "aside", "--rm", "--", program.to_str().unwrap(), "hook"], &event);
    visit(&lab, &["new", "agent-1"], &event);
    lab.checkout("another");
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1", "another"]);
}

/// Nobody else protects it when the subagent that it was made for has stopped, or when the session of that one is gone.
#[test]
fn a_checkout_stays_as_long_as_a_guest_works_there() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "slots = 1\n")]);
    // The other session is in `shop-1`.
    let top = lab.root().join("shop-2");
    let create = json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "agent-1" });
    let start = json!({ "hook_event_name": "SubagentStart", "cwd": top, "agent_id": "1" });
    write(lab.root(), &[("create", &create.to_string()), ("start", &start.to_string())]);
    let program = std::path::absolute(env!("CARGO_BIN_EXE_agentree")).unwrap().display().to_string();
    let unix = format!("'{program}' hook < ../create; '{program}' hook < ../start; echo ready; cat");
    let windows = format!(r"{program} hook < ..\create & {program} hook < ..\start & echo ready & findstr x");
    let mut session = another_session(&lab, &["run", "aside", "--rm", "--"]);
    session.args(line(&unix, &windows)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut session = session.spawn().unwrap();
    let mut said = BufReader::new(session.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert!(said.any(|line| line.trim_end().ends_with("ready")), "the session has ended");
    lab.checkout("another");

    let process = std::process::id().to_string();
    let event = json!({ "hook_event_name": "SessionStart", "cwd": top, "session_id": "guest" });
    assert_eq!(lab.hook_with(&event, &[("CLAUDE_PID", Path::new(&process))]).code, 0);
    lab.stop(&top, "1");
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["aside", "agent-1", "another"]);
    session.kill().unwrap();
    session.wait().unwrap();
    // What it has started ends together with its input.
    said.for_each(drop);
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1", "another"]);
}

#[test]
fn whoever_comes_to_a_checkout_whose_subagent_has_stopped_keeps_it() {
    let lab = Lab::new(&[("a.txt", "")]);
    let process = std::process::id().to_string();
    let tell = |event: &Value| lab.hook_with(event, &[("CLAUDE_PID", Path::new(&process))]).out;
    let top = tell(&json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "agent-1" }));
    let top = Path::new(top.trim_end());
    tell(&json!({ "hook_event_name": "SubagentStart", "cwd": top, "agent_id": "1" }));
    lab.stop(top, "1");
    tell(&json!({ "hook_event_name": "SessionStart", "cwd": top, "session_id": "other" }));
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1"]);
}

/// As if `agentree tidy` had it at that moment.
#[test]
fn a_subagent_is_told_only_about_a_checkout_that_it_has() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = start(&lab, "agent-1", "1");
    let slots = lab.main.join(".git/agentree/slots");
    let lock = std::fs::File::options().write(true).open(slots.join("shop-1.lock")).unwrap();
    lock.lock().unwrap();
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| lab.hook("SubagentStart", &top, &[("agent_id", "1")]));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut slot = lab.slots().remove(0);
        slot["phase"] = "trash".into();
        write(&slots, &[("shop-1.json", &slot.to_string())]);
        let _ = lock.unlock();
        assert_eq!(hook.join().unwrap(), "");
    });
}

/// As if somebody repeated a preparation that takes long.
#[test]
fn a_subagent_learns_about_a_checkout_on_which_somebody_is_at_work() {
    let lab = Lab::new(&[SERVER]);
    let top = start(&lab, "agent-1", "1");
    let lock = lab.main.join(".git/agentree/slots/shop-1.lock");
    let lock = std::fs::File::options().write(true).open(lock).unwrap();
    lock.lock().unwrap();
    assert!(lab.hook("SubagentStart", &top, &[("agent_id", "1")]).contains("http://localhost:"));
}

#[test]
fn a_session_that_was_resumed_keeps_the_checkouts_of_its_subagents() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "slots = 1\n")]);
    let top = start(&lab, "agent-1", "1");
    write(&top, &[("a.txt", "work")]);
    lab.commit_in(&top, "work");
    let mut slot = lab.slots().remove(0);
    slot["lease"]["holder"] = json!({ "pid": u32::MAX, "started": 1, "name": "claude" });
    write(&lab.main, &[(".git/agentree/slots/shop-1.json", &slot.to_string())]);
    let input = json!({ "hook_event_name": "SubagentStart", "cwd": top, "session_id": "s", "agent_id": "1" });
    let process = std::process::id().to_string();
    assert_eq!(lab.hook_with(&input, &[("CLAUDE_PID", Path::new(&process))]).code, 0);
    lab.checkout("another");
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["agent-1", "another"]);
}

#[test]
fn a_removed_worktree_with_work_can_be_entered_again() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = create(&lab, "x");
    write(&top, &[("a.txt", "work")]);
    lab.hook("WorktreeRemove", &lab.main, &[("worktree_path", top.to_str().unwrap())]);
    assert_eq!(lab.list()[0]["state"], "kept");
    lab.hook("SessionStart", &top, &[]);
    assert_eq!((lab.git_in(&top, &["branch", "--show-current"]), read(top.join("a.txt"))), ("x".into(), "work".into()));
}

#[test]
fn a_session_in_a_checkout_that_was_given_up_learns_about_this_one() {
    let lab = Lab::new(&[SERVER]);
    let top = lab.checkout("x");
    write(&top, &[("draft.txt", "work")]);
    lab.agentree(&["rm", "x"]);
    write(&lab.main, &[("a.txt", "")]);
    lab.commit("second");
    lab.git(&["branch", "-f", "x", "main"]);
    let other = lab.checkout("x");
    let context = lab.hook("SessionStart", &top, &[]);
    let port = |top: &Path| {
        let slot = lab.slots().into_iter().find(|slot| slot["path"] == top.to_str().unwrap()).unwrap();
        format!("--port {}", slot["base_port"])
    };
    assert!(context.contains(&port(&top)) && !context.contains(&port(&other)), "{context}");
    assert!(context.contains("x has gone on somewhere else"), "{context}");
}

#[test]
fn a_session_in_a_checkout_without_a_branch_makes_none() {
    let lab = Lab::new(&[SERVER]);
    lab.git(&["tag", "v1.0"]);
    let top = PathBuf::from(lab.agentree(&["new", "--detach", "v1.0"]).out.trim_end());
    write(&top, &[("draft.txt", "work")]);
    lab.agentree(&["rm", "v1.0"]);
    assert!(lab.hook("SessionStart", &top, &[]).contains("prepared by agentree"));
    assert_eq!((lab.slots().len(), lab.git(&["branch", "--format=%(refname:short)"])), (1, "main".into()));
    assert!(top.join("draft.txt").exists());
}

#[test]
fn removing_an_unknown_worktree_changes_nothing() {
    let lab = Lab::new(&[("a.txt", "")]);
    let other = lab.root().join("other");
    lab.git(&["worktree", "add", "-q", other.to_str().unwrap()]);
    lab.hook("WorktreeRemove", &lab.main, &[("worktree_path", other.to_str().unwrap())]);
    assert!(other.join("a.txt").exists());
}

#[test]
fn a_worktree_that_claude_code_has_made_is_prepared() {
    let lab = Lab::new(&[(".gitignore", ".env\n.claude/worktrees\n"), SERVER]);
    write(&lab.main, &[(".env", "PORT=3000\n")]);
    let (theirs, own) = (lab.main.join(".claude/worktrees/x"), lab.root().join("by-hand"));
    lab.git(&["worktree", "add", "-q", theirs.to_str().unwrap()]);
    lab.git(&["worktree", "add", "-q", own.to_str().unwrap()]);
    assert!(lab.hook("SessionStart", &theirs, &[]).contains("prepared by agentree"));
    assert_eq!(lab.hook("SessionStart", &own, &[]), "");
    assert!(read(theirs.join(".env")).starts_with("PORT=2") && !own.join(".env").exists());
}

const SANDBOX: &str = r#"{"sandbox": {"enabled": true}}"#;

#[test]
fn nothing_of_the_repository_runs_outside_of_the_sandbox() {
    let config = "setup = \"echo yes > it-has-run\"\n";
    let lab = Lab::new(&[("agentree.toml", config), (".claude/settings.json", SANDBOX)]);
    let top = create(&lab, "x");
    let context = lab.hook("SessionStart", &top, &[]);
    assert!(
        !top.join("it-has-run").exists() && context.contains("Run it yourself: echo yes > it-has-run"),
        "{context}"
    );
}

/// Makes a repository in a directory, whose settings name programs that git starts when it compares or writes files, and
/// when it brings a submodule. Returns the file that shows whether one has run.
fn with_programs(lab: &Lab, dir: &Path) -> PathBuf {
    std::fs::write(lab.root().join("gitconfig"), "[protocol \"file\"]\n\tallow = always\n").unwrap();
    let proof = lab.root().join("it-has-run");
    let program = format!("echo yes > '{}'; cat", proof.display());
    // The link of a submodule or of a worktree
    let _ = std::fs::remove_file(dir.join(".git"));
    write(dir, &[("a.py", "1\n")]);
    lab.git_in(dir, &["init", "-q"]);
    write(dir, &[(".git/info/attributes", "* filter=own\n")]);
    lab.git_in(dir, &["submodule", "--quiet", "add", lab.main.to_str().unwrap(), "inner"]);
    lab.commit_in(dir, "first");
    lab.git_in(dir, &["submodule", "--quiet", "deinit", "--force", "inner"]);
    let update = format!("!{program} #");
    for (name, value) in
        [("filter.own.clean", &program), ("filter.own.smudge", &program), ("submodule.inner.update", &update)]
    {
        lab.git_in(dir, &["config", name, value]);
    }
    std::thread::sleep(std::time::Duration::from_millis(60));
    write(dir, &[("a.py", "1\n")]);
    lab.git_in(dir, &["--no-optional-locks", "status"]);
    std::fs::remove_file(&proof).expect("the test proves nothing");
    proof
}

/// Git runs programs that its settings name, and an agent can write those of a repository that it has made itself.
#[test]
fn a_repository_that_an_agent_has_made_runs_nothing_outside_of_the_sandbox() {
    let (_library, lab) = Lab::with_submodule(&[("lib.txt", "1\n")]);
    let setup = ("agentree.toml", "setup = \"exit 0\"\n");
    write(&lab.main, &[(".claude/settings.json", SANDBOX), (".gitignore", "deps/\n"), ("mix.exs", ""), setup]);
    lab.commit("settings");
    let tops = ["a", "b"].map(|name| create(&lab, name));
    let proof = with_programs(&lab, &lab.main.join("lib"));
    assert_eq!(read(create(&lab, "c").join("lib/lib.txt")), "1\n");
    assert!(!proof.exists(), "in the main checkout");
    for (name, top, place, kept) in
        [("a", &tops[0], "lib", "shop-1"), ("b", &tops[1], "deps/own", "shop/.git/agentree/kept/shop-2")]
    {
        with_programs(&lab, &top.join(place));
        // The command for the setup did not run, so the preparation is repeated.
        assert_eq!(create(&lab, name), *top);
        assert!(!proof.exists(), "{place} was prepared again");
        lab.hook("WorktreeRemove", &lab.main, &[("worktree_path", top.to_str().unwrap())]);
        lab.settle();
        assert!(!proof.exists(), "{place} was given back");
        assert!(lab.root().join(kept).join(place).join("a.py").exists());
    }
}

#[test]
fn an_agent_learns_who_else_uses_its_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = create(&lab, "x");
    let context = lab.hook("SessionStart", &top, &[]);
    assert!(!context.contains("in use by"), "{context}");
    let mut other = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
    other.args(["run", "x", "--"]).args(line("echo ready; cat", "echo ready & findstr x"));
    let mut other = other.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(other.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert!(said.any(|line| line.trim_end().ends_with("ready")), "it has ended");
    let context = lab.hook("SessionStart", &top, &[]);
    drop(other.stdin.take());
    other.wait().unwrap();
    assert!(context.contains(&format!("also in use by {} (pid", line("", "")[0])), "{context}");
}

/// Otherwise somebody who goes on with a session would work in the main checkout.
#[test]
fn checkouts_of_sessions_stay_for_longer_than_those_of_subagents() {
    let lab = Lab::new(&[("a.txt", ""), ("agentree.toml", "slots = 1\n")]);
    let begin = |name: &str| lab.hook("SessionStart", &create(&lab, name), &[]);
    let end_all = || {
        lab.slots().iter().filter(|slot| slot["phase"] == "ready").for_each(|slot| {
            end_agent_of(&lab, slot["id"].as_str().unwrap());
        });
        lab.an_hour_later();
    };
    begin("a");
    begin("b");
    start(&lab, "agent-1", "1");
    end_all();
    assert_eq!(ready(&lab), ["a", "b"]);
    begin("c");
    end_all();
    assert_eq!(ready(&lab), ["b", "c"], "there were more than twice as many as allowed");
    let mut slot = lab.slots().into_iter().find(|slot| slot["lease"]["name"] == "b").unwrap();
    slot["used"] = (slot["used"].as_u64().unwrap() - 14 * 24 * 60 * 60).into();
    write(&lab.main, &[(&format!(".git/agentree/slots/{}.json", slot["id"].as_str().unwrap()), &slot.to_string())]);
    lab.an_hour_later();
    assert_eq!(ready(&lab), ["c"]);
}

#[test]
fn a_resumed_session_learns_how_to_get_a_checkout_again_after_its_own_was_given_back() {
    let lab = Lab::new(&[("a.txt", "")]);
    let top = create(&lab, "x");
    lab.hook("SessionStart", &top, &[]);
    lab.hook("SessionStart", &top, &[("source", "clear"), ("session_id", "after /clear")]);
    let begin = |source| lab.hook("SessionStart", &lab.main, &[("source", source), ("session_id", "after /clear")]);
    assert_eq!(begin("resume"), "");
    lab.agentree(&["rm", "x"]);
    let context = begin("resume");
    assert!(context.ends_with(": agentree new x\n"), "{context}");
    assert_eq!(begin("clear"), "");
}

/// As if the agent that has used a checkout had ended an hour ago.
fn end_agent_of(lab: &Lab, id: &str) {
    let mut slot = lab.slots().into_iter().find(|slot| slot["id"] == id).unwrap();
    slot["lease"]["holder"] = json!({ "pid": u32::MAX, "started": 1, "name": "claude" });
    slot["used"] = (slot["used"].as_u64().unwrap() - 3600).into();
    write(&lab.main, &[(&format!(".git/agentree/slots/{id}.json"), &slot.to_string())]);
}

#[test]
fn nothing_runs_either_if_a_checkout_leads_to_such_a_repository() {
    let lab = Lab::new(&[("agentree.toml", "slots = 1\n"), (".claude/settings.json", SANDBOX)]);
    let [top, _] = ["a", "b"].map(|name| create(&lab, name));
    let proof = with_programs(&lab, &top);
    end_agent_of(&lab, "shop-1");
    lab.an_hour_later();
    assert!(!proof.exists() && top.join("a.py").exists());
}

/// The background process goes through all checkouts, whoever has started it.
#[test]
fn nothing_runs_in_the_background_if_one_of_the_branches_asks_for_a_sandbox() {
    let lab = Lab::new(&[("agentree.toml", "slots = 1\n"), (".gitignore", "deps/\n"), ("mix.exs", "")]);
    lab.git(&["switch", "-q", "-c", "a"]);
    write(&lab.main, &[(".claude/settings.json", SANDBOX)]);
    lab.commit("sandbox");
    lab.git(&["switch", "-q", "main"]);
    let [top, _] = ["a", "b"].map(|name| create(&lab, name));
    let proof = with_programs(&lab, &top.join("deps/own"));
    end_agent_of(&lab, "shop-1");
    create(&lab, "b");
    let (kept, start) = (lab.main.join(".git/agentree/kept/shop-1/deps/own/a.py"), std::time::Instant::now());
    while !kept.exists() && start.elapsed().as_secs() < 20 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(kept.exists() && !proof.exists());
}

#[test]
fn a_sandbox_that_only_the_branch_asks_for_counts() {
    let lab = Lab::new(&[("agentree.toml", "setup = \"echo yes > it-has-run\"\n")]);
    lab.git(&["switch", "-q", "-c", "x"]);
    write(&lab.main, &[(".claude/settings.json", SANDBOX)]);
    lab.commit("sandbox");
    lab.git(&["switch", "-q", "main"]);
    assert!(!create(&lab, "x").join("it-has-run").exists());
    assert!(lab.git_in(&lab.checkout("y"), &["status", "--short"]).contains("it-has-run"));
}

#[cfg(unix)]
#[test]
fn a_sandbox_that_is_switched_on_for_the_session_alone_counts() {
    let lab = Lab::new(&[("agentree.toml", "setup = \"echo yes > it-has-run\"\n")]);
    let start = lab.checkout("with-sandbox");
    write(&start, &[(".claude/settings.json", SANDBOX)]);
    let event = |name: &str| json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": name });
    let has_run = |said: common::Said| Path::new(said.out.trim_end()).join("it-has-run").exists();
    assert!(has_run(lab.hook_with(&event("a"), &[])));
    assert!(!has_run(lab.hook_with(&event("b"), &[("CLAUDE_PROJECT_DIR", &start)])));
    // The shell stands for Claude Code, which runs the hook.
    let words = ["-c", "\"$0\" hook; exit $?", env!("CARGO_BIN_EXE_agentree"), "--settings", SANDBOX];
    assert!(!has_run(common::tell(lab.command("sh", &lab.main).args(words), &event("c"))));
}

/// The sandbox lets a subagent write and commit where Claude Code itself would have made its worktree, but not in a
/// worktree elsewhere.
#[test]
fn people_and_subagents_learn_how_to_work_in_a_sandbox() {
    let lab = Lab::new(&[(".gitignore", "agentree.toml\n")]);
    let line = "dir = \".claude/worktrees\"";
    let are_told = |id: &str| {
        let context = lab.hook("SubagentStart", &create(&lab, &format!("agent-{id}")), &[("agent_id", id)]);
        (lab.agentree(&["init"]).out.contains(line), context.contains(&line.replace('"', "\\\"")))
    };
    assert_eq!(are_told("1"), (false, false));
    write(&lab.main, &[(".claude/settings.local.json", SANDBOX)]);
    assert_eq!(are_told("2"), (true, true));
    write(&lab.main, &[("agentree.toml", line)]);
    assert_eq!(are_told("3"), (false, false));
}

#[test]
fn setup_commands_run_without_a_sandbox() {
    let lab = Lab::new(&[("agentree.toml", "setup = \"echo yes > it-has-run\"\n")]);
    assert!(create(&lab, "x").join("it-has-run").exists());
}

#[test]
fn installing_and_removing_the_hooks_leaves_no_trace() {
    let lab = Lab::new(&[("a.txt", "")]);
    let path = lab.main.join(".claude/settings.local.json");
    let old = "{\n  \"permissions\": {\n    \"allow\": []\n  }\n}\n";
    write(&lab.main, &[(".claude/settings.local.json", old)]);
    let said = lab.agentree(&["init"]).out;
    let new: Value = serde_json::from_str(&read(&path)).unwrap();
    assert!(new["hooks"]["WorktreeCreate"].is_array() && said.contains("claude --worktree"), "{said}");
    assert_eq!(lab.git(&["status", "--porcelain"]), "");
    lab.agentree(&["init", "--remove"]);
    assert_eq!(read(&path), old);
    // As PowerShell writes it.
    write(&lab.main, &[(".claude/settings.local.json", &format!("\u{feff}{old}"))]);
    lab.agentree(&["init"]);
}

/// A checkout has a copy of the settings, and that is what a session there reads.
#[test]
fn the_hooks_in_a_checkout_change_together_with_those_of_the_main_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    lab.agentree(&["init"]);
    let copy = create(&lab, "x").join(".claude/settings.local.json");
    let new = read(&copy);
    let program =
        serde_json::from_str::<Value>(&new).unwrap()["hooks"]["SessionStart"][0]["hooks"][0]["command"].clone();
    std::fs::write(&copy, new.replace(&program.to_string(), "\"/earlier/agentree\"")).unwrap();
    assert_ne!(read(&copy), new);
    lab.agentree(&["init"]);
    assert_eq!(read(&copy), new);
    lab.agentree(&["init", "--remove"]);
    assert_eq!(read(&copy), "{}\n");
}

#[test]
fn nothing_is_changed_behind_a_link_in_a_checkout() {
    let lab = Lab::new(&[("a.txt", "")]);
    lab.agentree(&["init"]);
    let copy = create(&lab, "x").join(".claude/settings.local.json");
    let theirs = lab.root().join("theirs.json");
    std::fs::rename(&copy, &theirs).unwrap();
    link(&theirs, &copy);
    let before = read(&theirs);
    lab.agentree(&["init", "--remove"]);
    assert!(read(&theirs) == before);
}

/// Version managers have a directory for each version, and a program in `PATH` that starts the right one.
#[cfg(unix)]
#[test]
fn hooks_survive_an_update_by_a_version_manager() {
    let lab = Lab::new(&[("a.txt", "")]);
    let versions = lab.root().join("versions").join(env!("CARGO_PKG_VERSION"));
    let (program, shims) = (versions.join("agentree"), lab.root().join("shims"));
    std::fs::create_dir_all(&versions).unwrap();
    common::copy_program(Path::new(env!("CARGO_BIN_EXE_agentree")), &program);
    let init = |path: &Path| {
        let mut command = lab.command(program.to_str().unwrap(), &lab.main);
        let said = say(command.arg("init").env("PATH", common::path_with(path))).out;
        let is_recorded = read(lab.main.join(".claude/settings.local.json")).contains(path.to_str().unwrap());
        (is_recorded, said.contains("after an update of agentree, run this again"))
    };
    assert_eq!(init(&versions), (true, true));
    common::write_program(&shims, "agentree", &format!("exec '{}' \"$@\"", program.display()), "");
    assert_eq!(init(&shims), (true, false));
}

#[cfg(unix)]
#[test]
fn settings_that_are_kept_elsewhere_stay_there_and_stay_private() {
    use std::os::unix::fs::PermissionsExt;
    let lab = Lab::new(&[("a.txt", "")]);
    let (elsewhere, link) = (lab.root().join("dotfiles.json"), lab.root().join("claude/settings.json"));
    std::fs::write(&elsewhere, "{}\n").unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::create_dir(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    lab.agentree(&["init", "--global"]);
    assert!(read(&elsewhere).contains("WorktreeCreate") && link.is_symlink());
    assert_eq!(std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o600);
    lab.agentree(&["init", "--global", "--remove"]);
    assert_eq!(read(&elsewhere), "{}\n");
}

/// Claude Code starts both at the same time and takes the worktree of the one that succeeds.
#[test]
fn worktrees_are_left_to_another_hook() {
    let hook = json!({ "hooks": { "WorktreeCreate": [{ "hooks": [{ "type": "command", "command": "make-one" }] }] } });
    let lab = Lab::new(&[(".claude/settings.json", &hook.to_string())]);
    let said = lab.hook_with(&json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "x" }), &[]);
    assert!(said.code != 0 && said.err.contains("another hook"), "{said:?}");
    assert_eq!((lab.slots().len(), lab.git(&["branch", "--list", "x"])), (0, String::new()));
    let theirs = lab.main.join(".claude/worktrees/x");
    lab.git(&["worktree", "add", "-q", theirs.to_str().unwrap()]);
    assert_eq!((lab.hook("SessionStart", &theirs, &[]), lab.slots().len()), (String::new(), 0));
}

#[test]
fn a_program_of_another_name_knows_its_own_hooks() {
    let lab = Lab::new(&[("a.txt", "")]);
    let program = lab.root().join(format!("tree{}", std::env::consts::EXE_SUFFIX));
    common::copy_program(Path::new(env!("CARGO_BIN_EXE_agentree")), &program);
    let command = || lab.command(program.to_str().unwrap(), &lab.main);
    assert_eq!(say(command().arg("init")).code, 0);
    let event = json!({ "hook_event_name": "WorktreeCreate", "cwd": lab.main, "name": "x" });
    let said = common::tell(command().arg("hook"), &event);
    assert!(Path::new(said.out.trim_end()).join("a.txt").exists(), "{said:?}");
    assert_eq!(say(command().args(["init", "--remove"])).code, 0);
}

#[test]
fn a_second_hook_for_worktrees_is_refused() {
    let hook = r#"{"hooks": {"WorktreeCreate": [{"hooks": [{"type": "command", "command": "mine.sh"}]}]}}"#;
    let lab = Lab::new(&[(".claude/settings.json", hook)]);
    let said = lab.agentree_in(&lab.main, &["init"]);
    assert!(said.code == 1 && said.err.contains("settings.json already has a hook"), "{}", said.err);
}

/// Runs the real Claude Code. It gets no key and an address where nobody answers, so it fails after it has
/// started, which is all that we need.
#[test]
#[ignore = "needs Claude Code"]
fn claude_code_starts_in_a_checkout_of_agentree() {
    let lab = Lab::new(&[SERVER]);
    lab.agentree(&["init"]);
    let run = |name: &str| {
        let mut command = lab.command("claude", &lab.main);
        for name in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_MODEL"] {
            command.env_remove(name);
        }
        command.env("ANTHROPIC_API_KEY", "none").env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9");
        command.envs([("CLAUDE_CODE_MAX_RETRIES", "0"), ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")]);
        say(command.args(["-p", "hi", "--worktree", name, "--output-format", "stream-json", "--verbose"]))
    };
    let said = run("feature");
    let top = lab.list()[0]["path"].as_str().unwrap().to_owned();
    assert!(said.out.contains(&format!("\"cwd\":\"{top}\"")), "{}\n{}", said.out, said.err);
    // Its files with variables are where it keeps its own state.
    let find = say(lab.command("sh", lab.root()).args(["-c", "cat claude/session-env/*/*.sh"]));
    assert!(find.out.contains("agentree' env"), "{find:?}");
    assert_eq!((run("feature").code, lab.list().len()), (1, 1));
}
