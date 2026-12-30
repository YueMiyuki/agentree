//! Compares agentree with `git worktree add` on a real repository:
//!
//! ```sh
//! AGENTREE_SPEED_REPO=~/projects/shop AGENTREE_SPEED_INSTALL='pnpm install' AGENTREE_SPEED_USE='pnpm build' \
//!     cargo test --release --test speed -- --ignored --nocapture
//! ```
//!
//! Nothing happens to the repository. The comparison works on a clone in the directory for temporary files, which
//! has to be on the same volume as your projects if the numbers are to mean anything for them.
//!
//! `AGENTREE_SPEED_CONFIG` is the contents of `agentree.toml`, and with `AGENTREE_SPEED_TRACE=1` each step is timed.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "this is test code")]

mod common;

use common::{Lab, say};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const ROUNDS: usize = 3;

/// How long the steps of a new checkout take, in the order of the table.
struct Times {
    ready: Duration,
    first: Duration,
    second: Duration,
}

fn setting(name: &str) -> String {
    std::env::var(format!("AGENTREE_SPEED_{name}")).unwrap_or_default()
}

/// Runs a command of the repository as a shell would.
fn run(lab: &Lab, dir: &Path, command: &str) -> Duration {
    let start = Instant::now();
    if !command.is_empty() {
        let (shell, flag) = if cfg!(windows) { ("cmd", "/c") } else { ("sh", "-c") };
        let said = say(lab.command(shell, dir).args([flag, command]));
        assert_eq!(said.code, 0, "{command}: {}{}", said.out, said.err);
    }
    start.elapsed()
}

/// Makes a checkout and uses it twice.
fn measure(lab: &Lab, make: impl FnOnce() -> PathBuf) -> Times {
    let start = Instant::now();
    let top = make();
    let ready = start.elapsed();
    let usage = setting("USE");
    Times { ready, first: run(lab, &top, &usage), second: run(lab, &top, &usage) }
}

fn print(name: &str, rounds: &[Times]) {
    let median = |time: fn(&Times) -> Duration| {
        let mut times: Vec<Duration> = rounds.iter().map(time).collect();
        times.sort();
        times[times.len() / 2].as_secs_f64()
    };
    let (ready, first, second) = (median(|t| t.ready), median(|t| t.first), median(|t| t.second));
    println!("{name:<36}{ready:>8.2} s{first:>10.2} s{second:>10.2} s");
}

#[test]
#[ignore = "takes long and needs a repository"]
fn compare_with_git_worktree_add() {
    let lab = Lab::clone_of(Path::new(&setting("REPO")));
    let config = setting("CONFIG");
    if !config.is_empty() {
        common::write(&lab.main, &[("agentree.toml", &config)]);
        lab.commit("settings");
    }
    let install = setting("INSTALL");
    run(&lab, &lab.main, &install);
    run(&lab, &lab.main, &setting("USE"));

    println!("\n{:<36}{:>10}{:>12}{:>12}", "", "ready", "first use", "second use");
    let plain = |round: usize| {
        measure(&lab, || {
            let name = format!("plain-{round}");
            let top = lab.root().join(&name);
            lab.git(&["worktree", "add", "-q", "-b", &name, top.to_str().unwrap()]);
            run(&lab, &top, &install);
            top
        })
    };
    print("git worktree add, then install", &(0..ROUNDS).map(plain).collect::<Vec<_>>());

    let new = |name: String| {
        measure(&lab, || {
            let mut command = lab.command(env!("CARGO_BIN_EXE_agentree"), &lab.main);
            // Tells how long each step takes.
            command.args(["new", &name]).env("AGENTREE_TRACE", setting("TRACE"));
            let said = say(&mut command);
            assert_eq!(said.code, 0, "{}", said.err);
            if !setting("TRACE").is_empty() {
                println!("{}", said.err);
            }
            PathBuf::from(said.out.trim_end())
        })
    };
    print("agentree new", &(0..ROUNDS).map(|round| new(format!("new-{round}"))).collect::<Vec<_>>());

    let start = Instant::now();
    for round in 0..ROUNDS {
        lab.agentree(&["rm", &format!("new-{round}")]);
    }
    let release = start.elapsed().as_secs_f64() / ROUNDS as f64;
    lab.settle();
    let again = (0..ROUNDS).map(|round| new(format!("again-{round}"))).collect::<Vec<_>>();
    print("agentree new, after agentree rm", &again);
    println!("{:<36}{release:>8.2} s", "agentree rm");
}
