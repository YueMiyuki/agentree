//! Coding agents: programs that work in a checkout on their own.

use crate::procs::{self, Process};
use crate::state::Holder;
use std::sync::OnceLock;

const KNOWN: [&str; 10] =
    ["aider", "amp", "claude", "codex", "copilot", "cursor-agent", "gemini", "goose", "opencode", "qwen"];
/// Programs that run the scripts of others.
const INTERPRETERS: [&str; 7] = ["bun", "deno", "node", "perl", "php", "python", "ruby"];

/// The name of the agent that a process is, if it is one that we know.
pub fn name_of(process: &Process) -> Option<&'static str> {
    known(&process.name).or_else(|| {
        let program = procs::program(process.pid)?;
        installed_as(&program.to_string_lossy(), || procs::arguments(process.pid))
    })
}

/// The agent that goes by a name. The package of one may be called `gemini-cli` or `qwen-code`.
fn known(name: &str) -> Option<&'static str> {
    let name = stem(name);
    let name = name.strip_suffix("-cli").or(name.strip_suffix("-code")).unwrap_or(&name);
    KNOWN.iter().find(|known| name == **known).copied()
}

/// Recognizes an agent by where its program is, or by the script that it runs.
fn installed_as(program: &str, words: impl FnOnce() -> Vec<String>) -> Option<&'static str> {
    // Some installers keep several versions, as in `claude/versions/2.1.0` and `cursor-agent/versions/2026.1.1/node`.
    let parts: Vec<&str> = split(program).collect();
    let by_place = parts.windows(2).filter(|pair| pair[1] == "versions").find_map(|pair| known(pair[0]));
    if by_place.is_some() {
        return by_place;
    }
    if !is_interpreter(program) {
        return None;
    }
    names_of_script(script(&words())?).iter().find_map(|name| known(name))
}

pub fn is_interpreter(program: &str) -> bool {
    INTERPRETERS.contains(&stem(program).trim_end_matches(|c: char| c.is_ascii_digit()))
}

/// The script among the words with which an interpreter was started.
pub fn script(words: &[String]) -> Option<&str> {
    let has_orders = words.first().is_some_and(|word| ["bun", "deno"].contains(&&*stem(word)));
    let mut words = words.iter().skip(1);
    while let Some(word) = words.next() {
        match word.as_str() {
            "run" if has_orders => {}
            // They load other scripts before it. `tsx` starts Node like that.
            "-r" | "--require" | "--import" => drop(words.next()),
            // Whoever describes itself in place of the first word may leave empty ones behind it.
            option if option.is_empty() || option.starts_with('-') => {}
            _ => return Some(word),
        }
    }
    None
}

/// The names under which people know a script: that of its file, and that of its package.
pub fn names_of_script(path: &str) -> Vec<String> {
    let parts: Vec<&str> = split(path).collect();
    let start = parts.iter().rposition(|part| *part == "node_modules").map_or(parts.len(), |at| at + 1);
    // As in `@google/gemini-cli` and `.bin/../vite`.
    let package = parts[start..].iter().find(|part| !part.starts_with(['@', '.']));
    parts.last().into_iter().chain(package).map(|name| stem(name)).collect()
}

/// The parts of a path as it is written on any system.
fn split(path: &str) -> impl Iterator<Item = &str> {
    path.split(['/', '\\'])
}

/// The name of a file without what comes after a dot.
fn stem(path: &str) -> String {
    let name = split(path).last().unwrap_or_default();
    name.split('.').next().unwrap_or_default().to_ascii_lowercase()
}

/// The agent that has started us, directly or through other programs. `None` if it was a person.
pub fn current() -> Option<Holder> {
    static CURRENT: OnceLock<Option<Holder>> = OnceLock::new();
    let holder =
        |process: &Process, name: &str| Holder { pid: process.pid, started: process.started, name: name.into() };
    let ancestor = || procs::ancestors().iter().find_map(|process| Some(holder(process, name_of(process)?)));
    let from_variable = || {
        let pid = std::env::var("CLAUDE_PID").ok()?.parse().ok()?;
        procs::find(pid).map(|process| holder(&process, "claude"))
    };
    CURRENT.get_or_init(|| ancestor().or_else(from_variable)).clone()
}

/// Whether a process is this one, has led to it, or is the agent that it works for. That one need not have led to it: the
/// shell between them may have ended.
pub fn is_ours(pid: u32) -> bool {
    procs::ancestors().iter().any(|process| process.pid == pid) || current().is_some_and(|agent| agent.pid == pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(program: &str, words: &str) -> Option<&'static str> {
        installed_as(program, || words.split(' ').map(str::to_owned).collect())
    }

    #[test]
    fn an_agent_is_known_by_its_script() {
        assert_eq!(name("/usr/bin/node", "node --max-old-space-size=8192 /usr/bin/gemini -p hi"), Some("gemini"));
        assert_eq!(name("/usr/bin/python3.13", "/x/venv/bin/python /x/.local/bin/aider"), Some("aider"));
        assert_eq!(name("/usr/bin/python3.13", "python -m aider"), Some("aider"));
    }

    #[test]
    fn an_agent_is_known_by_the_package_of_its_script() {
        let place = "node /x/node_modules/npm/node_modules/@google/gemini-cli/dist/index.js --experimental-acp";
        assert_eq!(name("/usr/bin/node", place), Some("gemini"));
        let place = r"node C:\x\node_modules\@qwen-code\qwen-code\cli-entry.js";
        assert_eq!(name(r"C:\nodejs\node.exe", place), Some("qwen"));
    }

    #[test]
    fn an_agent_is_known_by_the_place_of_its_versions() {
        assert_eq!(name("/x/.local/share/claude/versions/2.1.355", "claude"), Some("claude"));
        let place = "/x/.local/share/cursor-agent/versions/2026.12.15-99da7c2";
        let words = format!("/x/.local/bin/agent --use-system-ca {place}/index.js");
        assert_eq!(name(&format!("{place}/node"), &words), Some("cursor-agent"));
    }

    #[test]
    fn what_is_loaded_before_a_script_is_not_the_script() {
        let words = ["node", "--require", "/x/preflight.cjs", "--import", "tsx", "--inspect", "server.ts", "a"];
        assert_eq!(script(&words.map(str::to_owned)), Some("server.ts"));
    }

    #[test]
    fn the_order_to_run_a_script_is_not_the_script() {
        let script_of = |line: &str| script(&line.split(' ').map(str::to_owned).collect::<Vec<_>>()).map(str::to_owned);
        assert_eq!(script_of("/x/bin/bun run --hot server.ts").as_deref(), Some("server.ts"));
        assert_eq!(script_of("deno run -A server.ts").as_deref(), Some("server.ts"));
        assert_eq!(script_of("node run").as_deref(), Some("run"));
    }

    #[test]
    fn what_only_mentions_an_agent_is_none() {
        assert_eq!(name("/usr/bin/less", "less claude.md"), None);
        assert_eq!(name("/usr/bin/node", "node /x/gemini/server.js"), None);
        assert_eq!(name("/usr/bin/python3.13", "python train.py --model gemini"), None);
        assert_eq!(name("/usr/bin/node", "node /x/node_modules/@github/copilot-language-server/dist/main.js"), None);
    }
}
