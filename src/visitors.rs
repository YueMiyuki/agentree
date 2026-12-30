//! Finds out who works in a checkout.
//!
//! When a checkout is given back, its servers have to end, because the next branch gets their ports. But somebody may
//! need what else runs there, such as a computation that takes days, and ending that is much worse than refusing to take
//! the checkout back. So only two kinds of programs are ended, with what they have started, and only if nobody has started
//! them by hand: those that listen on a port of the checkout, and those from our lists. Any other program keeps the
//! checkout as it is, and with it the servers that it has started, because it may need them.

use crate::agents;
use crate::compose;
use crate::containers;
use crate::path::file_name;
use crate::ports::BLOCK;
use crate::procs::{self, Process};
use crate::start;
use crate::state::Slot;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Daemons and language servers. Whoever needs one starts it again without being told.
const HELPERS: [&str; 9] = [
    "clangd",
    "dmypy",
    "eslint_d",
    "gopls",
    "prettierd",
    "pyright-langserver",
    "rust-analyzer",
    "tsserver",
    "typescript-language-server",
];
/// They run a program again whenever files change.
const WATCHERS: [&str; 6] = ["air", "cargo-watch", "entr", "nodemon", "watchexec", "watchmedo"];
/// Like development servers, these watch files if they are told to. Otherwise somebody may wait for what they build.
const BUILDERS: [&str; 6] = ["esbuild", "postcss", "rollup", "sass", "tailwindcss", "tsc"];
/// They do nothing but run other programs.
const RUNNERS: [&str; 18] = [
    "concurrently",
    "cross-env",
    "dotenv",
    "dotenvx",
    "env-cmd",
    "go",
    "make",
    "mise",
    "npm",
    "npm-run-all",
    "nx",
    "pnpm",
    "run-p",
    "run-s",
    "tsx",
    "turbo",
    "uv",
    "yarn",
];
/// Directories in which the programs of packages are.
const PACKAGES: [&str; 5] = ["node_modules", ".venv", "venv", "site-packages", "vendor"];

/// These leave a server or a connection in the background, which later commands use from anywhere.
const CONNECTIONS: [&str; 5] = ["adb", "colima", "limactl", "ollama", "ssh"];
/// Programs that have nothing to do with the directory in which somebody has started them: they hold sessions or windows, or
/// serve the whole machine. What we do in the background runs git in the checkout, and that process has our name at first.
const BYSTANDERS: [&str; 26] = [
    "agentree",
    "alacritty",
    "brave",
    "chrome",
    "chrome-headless-shell",
    "chromium",
    "conhost",
    "firefox",
    "foot",
    "ghostty",
    "git-bash",
    "gnome-terminal-server",
    "google",
    "kitty",
    "konsole",
    "mintty",
    "msedge",
    "mspdbsrv",
    "openconsole",
    "screen",
    "tmux",
    "vctip",
    "wezterm-gui",
    "wezterm-mux-server",
    "xterm",
    "zellij",
];
/// Editors with windows of their own. They notice that files are gone, and nothing is lost by that.
const EDITORS: [&str; 30] = [
    "antigravity",
    "clion",
    "code",
    "code-insiders",
    "code-oss",
    "codium",
    "cursor",
    "devin",
    "goland",
    "idea",
    "idea64",
    "kate",
    "kiro",
    "nova",
    "phpstorm",
    "positron",
    "pycharm",
    "rider",
    "rubymine",
    "rustrover",
    "studio",
    "sublime",
    "sublime_text",
    "trae",
    "vscodium",
    "webstorm",
    "windsurf",
    "xcode",
    "zed",
    "zed-editor",
];
const SHELLS: [&str; 11] = ["bash", "cmd", "dash", "fish", "ksh", "nu", "powershell", "pwsh", "sh", "tcsh", "zsh"];

/// How long to wait for git.
const PATIENCE: Duration = Duration::from_secs(if cfg!(debug_assertions) { 10 } else { 1 });
/// How long a server may take to save its data. Docker waits as long.
const SAVING: Duration = Duration::from_secs(10);

/// What a program in a checkout means to somebody who wants to give the checkout back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// An agent, something that somebody has started by hand, or a program that we do not know.
    User,
    /// It listens on a port of the checkout, or a watcher runs it. It may have something to save when it ends.
    Server,
    /// A development server, or something else that watches files. It has nothing to save, but somebody may miss it.
    Watcher,
    /// A daemon or a language server, which nobody misses.
    Helper,
    /// One of these has started it, and usually ends it as well.
    Companion,
    /// It only runs one of these, as `npm run dev` does, and ends together with it.
    Runner,
}

/// Who is in a checkout, apart from those who have started us.
#[derive(Debug, Default)]
pub struct Visitors {
    programs: Vec<(Role, Process)>,
    /// Names of containers that have files of the checkout, except for those of its Compose projects, which go with it.
    containers: Vec<String>,
}

/// A program that stands in a checkout.
struct Guest {
    process: Process,
    /// It and all that led to it, nearest first.
    chain: Vec<Process>,
}

/// What is known about a running program. Paths in the checkout are written as they are from there.
#[derive(Default)]
struct Program {
    /// Its own file. Empty if the system does not tell, as macOS after somebody has deleted it.
    file: String,
    words: Vec<String>,
    /// See [`Process::is_copy`].
    is_copy: bool,
    /// The directory in which it runs, and those above it in the checkout.
    dirs: Vec<PathBuf>,
}

impl Visitors {
    pub fn of(slot: &Slot) -> Self {
        let projects = [&compose::projects_of(slot)[..], &slot.leftovers[..]].concat();
        let mut found = Self { containers: containers::working_in(&slot.path, &projects), ..Self::default() };
        let mut unclear = Vec::new();
        for process in working_in(&slot.path) {
            let guest = Guest { chain: procs::chain(process.pid), process };
            match guest.is_needed(slot) {
                Some(true) => found.programs.push((Role::User, guest.process)),
                Some(false) => {}
                None => unclear.push(guest),
            }
        }
        found.sort_out(unclear, slot);
        // Some may have ended meanwhile.
        found.programs.retain(|(_, process)| procs::is_running(process));
        // An agent may use a checkout without standing in it, and so may a command that is just about to begin.
        for (user, process) in slot.users().filter(|(_, process)| !agents::is_ours(process.pid)) {
            if let Some((_, known)) = found.programs.iter_mut().find(|(_, known)| known.pid == process.pid) {
                // As people have called it. The system may only know its interpreter.
                known.name.clone_from(&user.name);
            } else if !is_idle(&process, &slot.path) {
                found.programs.push((Role::User, Process { name: user.name.clone(), ..process }));
            }
        }
        found
    }

    /// The containers and the programs with some of the roles, in words. `None` if there are none.
    pub fn in_words(&self, is_meant: impl Fn(Role) -> bool) -> Option<String> {
        let mut words: Vec<String> = self.containers.iter().map(|name| format!("the container {name}")).collect();
        let programs = self.programs(is_meant);
        if !programs.is_empty() {
            words.push(names(&programs));
        }
        (!words.is_empty()).then(|| words.join(", "))
    }

    /// Whether the agent that has started us has started all servers and watchers, too.
    pub fn has_only_own_servers(&self) -> bool {
        let Some(agent) = agents::current() else { return false };
        let is_own = |process: &Process| procs::chain(process.pid).iter().any(|above| above.pid == agent.pid);
        self.programs(|role| matches!(role, Role::Server | Role::Watcher)).iter().all(is_own)
    }

    fn programs(&self, is_meant: impl Fn(Role) -> bool) -> Vec<Process> {
        self.programs.iter().filter(|(role, _)| is_meant(*role)).map(|(_, process)| process.clone()).collect()
    }

    /// Ends everything but users, and waits until it has left the checkout. Only a watcher or a helper that does not
    /// comply is killed. Returns what has ended, and who is there after that.
    pub fn end(self, slot: &Slot) -> (Vec<Process>, Self) {
        // In this order, because only the first ones are named.
        let roles = [Role::Server, Role::Watcher, Role::Helper, Role::Companion, Role::Runner];
        let [servers, watchers, helpers, companions, runners] = roles.map(|role| self.programs(|other| other == role));
        let others = [watchers, helpers].concat();
        let mut ended = [&servers[..], &others, &companions, &runners].concat();
        if ended.is_empty() {
            return (ended, self);
        }
        let ask = |programs: &[Process]| {
            procs::ask_to_end(programs);
            have_left(programs, &slot.path)
        };
        // Many programs end at once when they are told for the second time, even while they save something. So a watcher
        // is stopped after what it runs. The others know best how to end what they have started, and may have told it
        // already. It is asked only if it is still there after the usual time. On Windows, nobody can do that.
        if ask(&servers) {
            procs::stop(&others, SAVING);
            if cfg!(unix) && !have_left(&companions, &slot.path) {
                ask(&companions);
            }
            have_left(&ended, &slot.path);
        }
        // A program leaves its directory a moment before it is gone.
        let left = procs::outlast(&ended, Duration::from_millis(200));
        ended.retain(|process| !left.contains(process));
        // Somebody may have come meanwhile. Some servers start another program when they end, which is gone in a moment.
        let start = Instant::now();
        loop {
            let left = Self::of(slot);
            if left.in_words(|_| true).is_none() || start.elapsed() > Duration::from_secs(2) {
                return (ended, left);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Tells what can be ended from what somebody may need.
    fn sort_out(&mut self, guests: Vec<Guest>, slot: &Slot) {
        if guests.is_empty() {
            return;
        }
        let program = |process: &Process| Program::of(process, &slot.path);
        let servers = procs::listening_on(slot.base_port..slot.base_port + BLOCK);
        let listens = |process: &Process| servers.iter().any(|(_, server)| server.pid == process.pid);
        let serves = |process: &Process| {
            let has_led_to = |guest: &Guest| guest.chain.iter().any(|above| above.pid == process.pid);
            guests.iter().any(|guest| listens(&guest.process) && has_led_to(guest))
        };
        let role = |process: &Process| program(process).role(listens(process), serves(process));
        let known: HashMap<u32, Role> =
            guests.iter().filter_map(|Guest { process, .. }| Some((process.pid, role(process)?))).collect();
        let is_known = |process: &Process| known.contains_key(&process.pid);
        let ways = guests.iter().map(|guest| &guest.chain).filter(|chain| chain.iter().any(is_known));
        // A program that is known is more than that, such as `tsx watch`.
        let only_runs = |pair: &&[Process]| !is_known(&pair[1]) && program(&pair[1]).only_runs(&program(&pair[0]));
        let runners: HashSet<u32> =
            ways.flat_map(|chain| chain.windows(2)).filter(only_runs).map(|pair| pair[1].pid).collect();
        // A development server consists of what it has started. Nest and other watchers run the program of the project.
        let runs_project = |program: Program| !program.is_builder() || program.is_among(&["nest"]);
        let is_known_as = |role: Role, process: &Process| known.get(&process.pid) == Some(&role);
        let is_watcher = |process: &Process| is_known_as(Role::Watcher, process) && runs_project(program(process));
        for Guest { process, chain } in guests {
            let mut starters = chain.iter().skip(1);
            let is_started = starters.clone().any(is_known);
            // Only the first program below a watcher is asked. That one knows best how to end what it has started, and so does
            // a server above the watcher.
            let is_watched = starters.find(|above| !runners.contains(&above.pid)).is_some_and(is_watcher)
                && !starters.any(|above| is_known_as(Role::Server, above));
            let role = match known.get(&process.pid) {
                Some(Role::Server) if cfg!(unix) && is_started && !is_watched => Role::Companion,
                Some(role) => *role,
                None if runners.contains(&process.pid) => Role::Runner,
                None if is_watched => Role::Server,
                None if is_started => Role::Companion,
                None => Role::User,
            };
            self.programs.push((role, process));
        }
    }
}

impl Guest {
    /// Whether somebody needs the program. `Some(false)` means that it does not matter: it stays, and nobody minds if the
    /// checkout is taken back. `None` means that it depends on what the program is.
    fn is_needed(&self, slot: &Slot) -> Option<bool> {
        let own_agent = agents::current().map(|agent| agent.pid);
        // What it has in common with us tells nothing about it.
        let apart = self.chain.iter().position(|above| agents::is_ours(above.pid)).unwrap_or(self.chain.len());
        let (apart, common) = self.chain.split_at(apart);
        if apart.is_empty() {
            return Some(false);
        }
        if apart.iter().any(|above| agents::name_of(above).is_some()) {
            return Some(true);
        }
        if is_idle(&self.process, &slot.path) || is_bystander(&self.process, &slot.path) || is_beside_us(&self.process)
        {
            return Some(false);
        }
        let is_by_hand = |above: &Process| above.terminal.is_some() && !is_waiting(above);
        let is_run = |above: &Process| slot.runs.iter().any(|run| run.pid == above.pid && run.started == above.started);
        // Some editors have a single process. Then it is the first one in common, if we were started in its terminal.
        let mut nearby = self.chain.iter().take(apart.len() + 1);
        if let Some(at) = nearby.position(|above| is_one_of(&EDITORS, above, &slot.path)) {
            // What an editor runs is part of it, apart from what somebody has started in one of its terminals. Each of them
            // has a number of its own, and usually a shell that waits. On Windows, only the shell is to be seen.
            let is_other_terminal = |above: &Process| cfg!(unix) && above.terminal != self.chain[at].terminal;
            let is_typed = |above: &Process| is_waiting(above) || is_by_hand(above) && is_other_terminal(above);
            return Some(apart[..at].iter().any(|above| is_typed(above) || is_run(above)));
        }
        if common.iter().any(|above| Some(above.pid) == own_agent) {
            // Agents run commands in a shell. What they start without one is part of their equipment, such as servers
            // for the tools that they use.
            let is_command = common.first().is_some_and(|above| Some(above.pid) != own_agent);
            return if is_command || apart.last().is_some_and(is_shell) { None } else { Some(false) };
        }
        apart.iter().any(|above| is_by_hand(above) || is_run(above)).then_some(true)
    }
}

impl Program {
    /// `top` is the directory of the checkout.
    fn of(process: &Process, top: &Path) -> Self {
        let dir = procs::directory(process.pid).unwrap_or_default();
        let from_top = |path: &Path| path.strip_prefix(top).unwrap_or(path).to_string_lossy().into_owned();
        Self {
            file: from_top(&procs::program(process.pid).unwrap_or_default()),
            words: procs::arguments(process.pid).iter().map(|word| from_top(Path::new(word))).collect(),
            is_copy: process.is_copy,
            dirs: dir.ancestors().take_while(|dir| dir.starts_with(top)).map(Path::to_path_buf).collect(),
        }
    }

    /// What it calls itself in place of the first word, or the name by which it was started.
    fn title(&self) -> String {
        let word = self.words.first().map(String::as_str).unwrap_or_default();
        let is_path = file_name(Path::new(word)) == file_name(Path::new(&self.file));
        // Whoever describes itself may name a directory later.
        let start = if is_path { word } else { word.split(' ').next().unwrap_or_default() };
        first_word(&file_name(Path::new(start)))
    }

    /// The script that it runs, if it is a shell or an interpreter.
    fn script(&self) -> Option<&str> {
        if is_in(&SHELLS, &self.title()) {
            return order_to_shell(&self.words).map(|at| &*self.words[at]);
        }
        if agents::is_interpreter(&self.file) { agents::script(&self.words) } else { None }
    }

    /// Whether the project may have made it. Then it can be called like something else that we know.
    fn is_own(&self) -> bool {
        let file = Path::new(self.script().unwrap_or(&self.file));
        !file.has_root() && !file.components().any(|part| PACKAGES.iter().any(|dir| part.as_os_str() == *dir))
    }

    /// The names under which it can be in a list. What the project has made has none.
    fn names(&self) -> Vec<String> {
        if self.is_own() {
            return Vec::new();
        }
        self.script().into_iter().flat_map(agents::names_of_script).chain([self.title()]).collect()
    }

    fn is_among(&self, list: &[&str]) -> bool {
        self.names().iter().any(|name| is_in(list, name))
    }

    /// Whether it builds the project, or serves it during development.
    fn is_builder(&self) -> bool {
        self.is_among(&BUILDERS) || self.names().iter().any(|name| start::is_server(name))
    }

    /// What it means to a checkout if nobody has started it by hand. `listens` tells whether it listens on a port of the
    /// checkout, and `serves` whether it or something that it has started does that. `None` if we do not know it.
    fn role(&self, listens: bool, serves: bool) -> Option<Role> {
        // Turborepo has a command of this name, and Nx a script in a directory of this name.
        let is_daemon = |order: &str| order.split(['/', '\\']).any(|part| part == "daemon");
        // The daemons of Spring describe themselves. Its client is a script, for which somebody waits.
        let is_spring = |title: &String| title.starts_with("spring server") || title.starts_with("spring app");
        if self.is_among(&HELPERS)
            || self.is_among(&["nx", "turbo"]) && agents::script(&self.words).is_some_and(is_daemon)
            || self.words.first().is_some_and(is_spring)
        {
            Some(Role::Helper)
        } else if self.is_among(&WATCHERS) || self.is_builder() && serves || self.watches() {
            Some(Role::Watcher)
        } else {
            listens.then_some(Role::Server)
        }
    }

    /// Whether it was told to go on and to wait for changes.
    fn watches(&self) -> bool {
        const OPTIONS: [&str; 4] = ["-w", "--watch", "--watch=always", "--watch=forever"];
        let at = self.script().and_then(|script| self.words.iter().position(|word| word == script));
        let of_node = &self.words[..at.unwrap_or(self.words.len())];
        // What comes after two dashes is for a program that it starts.
        let rest = self.words.iter().skip(at.unwrap_or(0) + 1).take_while(|word| *word != "--");
        let has_command = rest.clone().next().is_some_and(|word| word == "watch");
        let has_option = rest.clone().any(|word| OPTIONS.contains(&&**word));
        // Node runs the script in another process, which it starts again and again.
        let is_node = self.title() == "node" && of_node.iter().any(|word| word.starts_with("--watch"));
        // Behind the script that `tsx` runs, there are options for that.
        is_node || has_command && self.is_among(&["tsx", "turbo"]) || (has_command || has_option) && self.is_builder()
    }

    /// Whether it does nothing but run another program, so that nobody needs it without that one.
    fn only_runs(&self, other: &Self) -> bool {
        // Django starts itself once more, to do that again after a change. Elsewhere, tests may start their server like that.
        let title = self.title();
        let is_same = title == other.title() && self.words.get(1..) == other.words.get(1..);
        self.is_runner() || title.starts_with("python") && is_same && !other.is_copy
    }

    /// Whether it does nothing but run other programs, whatever these are.
    fn is_runner(&self) -> bool {
        let title = self.title();
        // As in `sh -c vite`. A file with commands may go on with something else, but `cmd` runs files like lines.
        let is_line = |word: &String| {
            let word = word.to_ascii_lowercase();
            let is_option = word.starts_with('-') && !word.starts_with("--");
            title == "cmd" || is_option && (word.ends_with('c') || word.ends_with("command"))
        };
        let has_line = || order_to_shell(&self.words).is_some_and(|at| self.words[..at].iter().any(is_line));
        let order = agents::script(&self.words).unwrap_or_default();
        let filters = || self.words.iter().take_while(|word| *word != order).any(|word| word.starts_with("--filter"));
        let is_task = match &*title {
            // With this option, it gives the checkout back itself.
            "agentree" => !self.words.iter().any(|word| word == "--rm"),
            "bunx" => true,
            // Bun also runs tests, and files whose ending nobody has to write. With a filter, the script is in another package.
            "bun" => filters() || order != "test" && start::has_script(order, &self.dirs),
            "deno" => order == "task",
            "node" => self.words.get(1).is_some_and(|word| word == "--run"),
            _ => false,
        };
        // Many projects have their own copy of Yarn.
        let is_yarn = self.script().is_some_and(|script| Path::new(script).starts_with(".yarn/releases"));
        self.is_among(&RUNNERS) || is_in(&SHELLS, &title) && has_line() || is_task || is_yarn
    }
}

/// The programs that stand in or beside some checkouts, each with its directory. To ask the system for all of them takes as
/// long as for one checkout.
pub fn around(slots: &[Slot]) -> Vec<(Process, PathBuf)> {
    let paths = slots.iter().map(|slot| &*slot.path);
    let shared = paths.reduce(|a, b| a.ancestors().find(|dir| b.starts_with(dir)).unwrap_or(Path::new("")));
    let programs = shared.map(procs::working_in).unwrap_or_default().into_iter();
    programs.filter_map(|process| procs::directory(process.pid).map(|dir| (process, dir))).collect()
}

/// The names of those among some programs who are in a checkout, for a list. What they have started there goes without
/// saying, and nobody asks Docker or waits for git.
pub fn glance(slot: &Slot, programs: &[(Process, PathBuf)]) -> Vec<String> {
    let lower = |path: &Path| PathBuf::from(path.as_os_str().to_ascii_lowercase());
    // On Windows, a program has the path as somebody has typed it.
    let is_inside =
        |dir: &Path| dir.starts_with(&slot.path) || cfg!(windows) && lower(dir).starts_with(lower(&slot.path));
    let standing = programs.iter().filter(|(process, dir)| is_inside(dir) && !is_git(process));
    let guests = standing.map(|(process, _)| Guest { chain: procs::chain(process.pid), process: process.clone() });
    let guests: Vec<Guest> = guests.filter(|guest| guest.is_needed(slot) != Some(false)).collect();
    let is_there = |pid: u32| guests.iter().any(|guest| guest.process.pid == pid);
    let first = guests.iter().map(|guest| &guest.process).filter(|process| !is_there(process.parent)).map(name_of);
    // An agent need not stand in its checkout, and a shell that waits for commands is in nobody's way.
    let others = slot.users().filter(|(_, process)| !is_there(process.pid) && !agents::is_ours(process.pid));
    first.chain(others.map(|(user, _)| user.name.clone())).collect::<BTreeSet<_>>().into_iter().collect()
}

/// Waits until programs have left a checkout. Returns whether they have.
fn have_left(programs: &[Process], dir: &Path) -> bool {
    let start = Instant::now();
    let is_there = |process: &Process| programs.iter().any(|known| known.pid == process.pid);
    while !programs.is_empty() && procs::working_in(dir).iter().any(is_there) {
        if start.elapsed() > SAVING {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Whether it is another program of the command line in which we are, as in `agentree rm x | tail`. A shell starts all of
/// them at once.
fn is_beside_us(process: &Process) -> bool {
    let [us, shell, ..] = procs::ancestors() else { return false };
    is_shell(shell) && process.parent == shell.pid && process.started.abs_diff(us.started) < procs::SECOND
}

/// Whether nobody stands in a directory. If a sandbox hides that, the answer is no.
pub fn is_deserted(dir: &Path) -> bool {
    !procs::is_blind() && working_in(dir).iter().all(|process| is_bystander(process, dir))
}

/// Whether a git works in a directory. If a sandbox hides that, the answer is yes.
pub fn has_git(dir: &Path) -> bool {
    procs::is_blind() || procs::working_in(dir).iter().any(is_git)
}

/// Programs that stand in a checkout.
///
/// After a commit, git looks for housekeeping to do. That takes a moment in the terminal, which is waited for. If
/// there is some, it goes on in the background, where it concerns the repository and not the checkout.
fn working_in(dir: &Path) -> Vec<Process> {
    let start = Instant::now();
    loop {
        let mut found = procs::working_in(dir);
        let is_at_work = |process: &Process| is_git(process) && process.terminal.is_some();
        if start.elapsed() > PATIENCE || !found.iter().any(is_at_work) {
            found.retain(|process| process.terminal.is_some() || !is_git(process));
            return found;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The name of a program without what depends on the system, and without what some add to describe their work, as in
/// `next-server (v16.1.0)` or `tmux: server`.
fn first_word(name: &str) -> String {
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    let name = name.split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.')).next().unwrap_or_default();
    name.strip_suffix(".exe").unwrap_or(name).to_owned()
}

fn is_git(process: &Process) -> bool {
    first_word(&process.name) == "git"
}

/// Whether a name is in a list. Linux cuts names after 15 characters.
fn is_in(list: &[&str], name: &str) -> bool {
    list.iter().any(|known| *known == name || name.len() == 15 && known.starts_with(name))
}

/// Whether a process is a program from a list, and not one that the project has made and called like that. After an update,
/// the file of a program that still runs may be gone. Then only the path by which it was started can tell where it was.
fn is_one_of(list: &[&str], process: &Process, top: &Path) -> bool {
    let is_inside = |path: &String| path.contains('/') && !path.starts_with('/');
    let is_own = |program: Program| match &*program.file {
        "" => program.words.first().is_some_and(is_inside),
        _ => program.is_own(),
    };
    is_in(list, &first_word(&process.name)) && !is_own(Program::of(process, top))
}

fn is_shell(process: &Process) -> bool {
    is_in(&SHELLS, &first_word(&process.name))
}

/// Whether a process is a shell in a terminal, which waits for somebody to type something. On Windows, nobody can tell
/// whether there is a terminal. What it runs is looked at anyway.
fn is_waiting(process: &Process) -> bool {
    let has_terminal = process.terminal.is_some() || cfg!(windows);
    let has_order = || order_to_shell(&procs::arguments(process.pid)).is_some();
    has_terminal && is_shell(process) && !has_order() && !procs::is_behind_another_user(process)
}

/// Whether a process is a shell that waits, or only runs such shells. On Windows, `cmd /c` stays around the shell of Git Bash
/// or MSYS2, and `agentree run` around any.
fn is_idle(process: &Process, top: &Path) -> bool {
    let is_runner = |process: &Process| Program::of(process, top).is_runner();
    if !is_runner(process) {
        return is_waiting(process);
    }
    let family = procs::family(process.pid);
    // The shell in a window of mintty is not among them, because it has lost its parent.
    let has_prompt = |process: &Process| is_waiting(process) || is_one_of(&["mintty"], process, top);
    family.iter().any(has_prompt)
        && family.iter().all(|process| is_waiting(process) || is_bystander(process, top) || is_runner(process))
}

/// Where the script or the command is among the words with which a shell was started. `None` if it waits for commands,
/// perhaps after a first one: editors start shells like that.
fn order_to_shell(words: &[String]) -> Option<usize> {
    let shell = words.first().map(|word| first_word(&file_name(Path::new(word)))).unwrap_or_default();
    let mut words = words.iter().enumerate().skip(1);
    while let Some((at, word)) = words.next() {
        match (&*shell, &*word.to_ascii_lowercase()) {
            (_, "-noexit" | "-noe" | "/k") => return None,
            // The next word belongs to the option. If it is a command, the shell waits for more afterwards.
            ("fish", "-c") if word == "-C" => drop(words.next()),
            ("nu", "-e")
            | ("powershell" | "pwsh", "-executionpolicy" | "-exec" | "-ex" | "-ep" | "-workingdirectory" | "-wd")
            | (_, "--init-file" | "--rcfile" | "--init-command" | "--execute" | "-o" | "+o") => drop(words.next()),
            (_, option) if option.is_empty() || option.starts_with(['-', '+']) => {}
            // As in `cmd /d /e:on /c`.
            (_, option) if matches!(option.as_bytes(), [b'/', _] | [b'/', _, b':', ..]) => {}
            _ => return Some(at),
        }
    }
    None
}

fn is_bystander(process: &Process, top: &Path) -> bool {
    is_one_of(&BYSTANDERS, process, top) || process.terminal.is_none() && is_one_of(&CONNECTIONS, process, top)
}

fn name_of(process: &Process) -> String {
    agents::name_of(process).map_or_else(|| process.name.clone(), str::to_owned)
}

/// A few programs in words.
pub fn names(processes: &[Process]) -> String {
    const SHOWN: usize = 4;
    let name = |process: &Process| format!("{} (pid {})", name_of(process), process.pid);
    let mut names: Vec<String> = processes.iter().take(SHOWN).map(name).collect();
    if processes.len() > SHOWN {
        names.push(format!("{} more", processes.len() - SHOWN));
    }
    names.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    /// A program that was started like this. `file` is its own one.
    fn program(file: &str, line: &str) -> Program {
        Program { file: file.to_owned(), words: words(line), ..Program::default() }
    }

    /// What such a program is if it does not listen on a port.
    fn role(file: &str, line: &str) -> Option<Role> {
        program(file, line).role(false, false)
    }

    /// The same for scripts that Node runs.
    fn roles<const N: usize>(lines: [&str; N]) -> [Option<Role>; N] {
        lines.map(|line| role("/usr/bin/node", line))
    }

    #[test]
    fn a_program_is_known_by_its_own_name() {
        assert_eq!(role("/usr/bin/rust-analyzer.exe", "rust-analyzer.exe"), Some(Role::Helper));
        assert_eq!(role("node_modules/.bin/watchexec", "watchexec make"), Some(Role::Watcher));
    }

    #[test]
    fn a_program_is_known_by_its_script() {
        let lines = [
            "node /usr/lib/node_modules/typescript/lib/tsserver.js --stdio",
            "node --inspect node_modules/.bin/nodemon server.js",
        ];
        assert_eq!(roles(lines), [Some(Role::Helper), Some(Role::Watcher)]);
        assert_eq!(role("/usr/bin/python3.13", ".venv/bin/python .venv/bin/dmypy start"), Some(Role::Helper));
    }

    #[test]
    fn a_program_is_known_by_what_it_says_about_itself() {
        let ruby = |title: &str| {
            let words = vec![title.to_owned(), String::new()];
            Program { words, ..program("/usr/bin/ruby", "") }.role(false, false)
        };
        let daemons =
            ["spring server | shop | started 3 mins ago", "spring app    | shop | started 3 mins ago | test mode"];
        assert_eq!(daemons.map(ruby), [Some(Role::Helper); 2]);
        assert_eq!(ruby("worker for /x/spring"), None);
        // The client waits for what somebody has asked it for.
        assert_eq!(role("/usr/bin/ruby", "ruby /usr/bin/spring rspec"), None);
    }

    #[test]
    fn a_program_is_not_known_by_its_arguments() {
        assert_eq!(role("/usr/bin/tail", "tail -f vendor/nodemon/data.csv"), None);
        assert_eq!(roles(["node bench.js node_modules/nodemon"]), [None]);
        assert_eq!(role("/usr/bin/python3.13", "python tune.py -m dmypy"), None);
        assert_eq!(role("/bin/sh", "sh -c nodemon"), None);
    }

    #[test]
    fn what_the_project_has_made_is_not_known_by_its_name() {
        assert_eq!(role("build/air", "build/air"), None);
        assert_eq!(roles(["node tools/nodemon.js"]), [None]);
        assert_eq!(role("/bin/dash", "/bin/sh ./air"), None);
    }

    #[test]
    fn a_program_whose_file_is_gone_is_not_known_by_its_name() {
        assert_eq!(Program { file: String::new(), ..program("air", "air") }.role(false, false), None);
    }

    #[test]
    fn a_builder_is_a_watcher_only_while_it_serves_or_watches() {
        let vite = "node node_modules/.bin/../vite/bin/vite.js";
        let builds = ["build", "build watch", "build -w", "build --watch=always"].map(|more| format!("{vite} {more}"));
        let watcher = Some(Role::Watcher);
        assert_eq!(roles(builds.each_ref().map(String::as_str)), [None, None, watcher, watcher]);
        assert_eq!(program("/usr/bin/node", vite).role(false, true), watcher);
        let nest = ["--watch", "", "-- -w 8"].map(|more| format!("node node_modules/.bin/nest start {more}"));
        assert_eq!(roles(nest.each_ref().map(String::as_str)), [watcher, None, None]);
    }

    #[test]
    fn a_watcher_is_known_by_its_own_options_and_not_by_those_of_a_script() {
        let watchers = [
            "node --watch-path=src server.js",
            "node --import tsx --watch server.mts",
            "node --test --watch",
            "node /x/node_modules/.bin/tsx watch server.ts",
            "node /x/node_modules/.bin/turbo watch dev",
        ];
        assert_eq!(roles(watchers), [Some(Role::Watcher); 5]);
        let others = [
            "node server.js --watch",
            "node --require /x/node_modules/tsx/preflight.cjs server.ts watch",
            "node /x/node_modules/.bin/tsx crunch.ts -w 8",
            "node /x/node_modules/.bin/tsx import.ts watch",
        ];
        assert_eq!(roles(others), [None; 4]);
        // Bun runs the script itself, which may have something to save.
        assert_eq!(role("/usr/bin/bun", "bun --watch server.ts"), None);
    }

    #[test]
    fn a_task_runner_is_a_helper_only_as_a_daemon() {
        assert_eq!(roles(["node node_modules/nx/src/daemon/server/start.js"]), [Some(Role::Helper)]);
        let turbo = |line: &str| role("node_modules/turbo-linux-64/bin/turbo", line);
        let lines = ["turbo --skip-infer daemon", "turbo run daemon --watch"];
        assert_eq!(lines.map(turbo), [Some(Role::Helper), None]);
    }

    #[test]
    fn only_some_programs_are_there_for_nothing_but_what_they_run() {
        let vite = program("/usr/bin/node", "node node_modules/.bin/vite");
        let only_runs = |file: &str, line: &str| program(file, line).only_runs(&vite);
        let npm = Program { words: vec!["npm run dev".into(), String::new()], ..program("/usr/bin/node", "") };
        assert!(npm.only_runs(&vite) && only_runs("/usr/bin/node", "node /usr/bin/yarn dev"));
        assert!(only_runs("/usr/bin/make", "make dev"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{"scripts": {"dev": "vite", "test": "vitest"}}"#).unwrap();
        let of_bun = |line| Program { dirs: vec![dir.path().into()], ..program("/usr/bin/bun", line) }.is_runner();
        let tasks = ["bun run dev", "bun --silent dev", "bun run --filter * serve", "bunx --bun vite"];
        assert_eq!(tasks.map(of_bun), [true; 4]);
        assert_eq!(["bun e2e", "bun dev.ts", "bun test", "bun e2e.ts --filter=login"].map(of_bun), [false; 4]);
        assert!(only_runs("/usr/bin/deno", "deno task dev") && !only_runs("/usr/bin/deno", "deno run dev.ts"));
        assert!(only_runs("/usr/bin/node", "node --run dev") && !only_runs("/usr/bin/node", "node dev.js --run"));
        assert!(only_runs("/usr/bin/mise", "mise run dev"));
        let of_agentree = |line| only_runs("/usr/bin/agentree", line);
        assert_eq!(["agentree run x", "agentree run --rm x"].map(of_agentree), [true, false]);
        let scripts = ["env-cmd", "run-p", "@dotenvx/dotenvx/src/cli/dotenvx.js", "npm-run-all/bin/run-s/index.js"];
        assert!(scripts.iter().all(|script| only_runs("/usr/bin/node", &format!("node node_modules/{script} dev"))));
        assert!(only_runs("/usr/bin/node", "node .yarn/releases/yarn-4.6.0.cjs dev"));
        assert!(only_runs("/bin/dash", "sh -c vite") && only_runs("/bin/bash", "bash -lc vite"));
        assert!(only_runs("cmd.exe", "cmd.exe /d /s /c vite") && only_runs("cmd.exe", "cmd.exe /x/d/c vite"));
        assert!(only_runs("pwsh.exe", "pwsh.exe -Command vite") && !only_runs("pwsh.exe", "pwsh.exe -File dev.ps1"));
        assert!(!only_runs("/bin/bash", "bash -e dev.sh"));
        assert!(!only_runs("/usr/bin/node", "node node_modules/.bin/jest"));
        assert!(!only_runs("/usr/bin/python3.13", "python test.py"));
        let shell = "/x/Program Files/Git/bin/bash";
        let words = [shell, "-c", "vite"].map(str::to_owned).to_vec();
        assert!(Program { words, ..program(shell, "") }.only_runs(&vite));
    }

    #[test]
    fn a_program_that_has_started_itself_again_is_there_for_nothing_else() {
        let django =
            |python: &str, port: u16| program("/usr/bin/python3.13", &format!("{python} manage.py runserver {port}"));
        assert!(django("python", 20_010).only_runs(&django("/x/.venv/bin/python", 20_010)));
        assert!(!django("python", 20_020).only_runs(&django("python", 20_010)));
        // The tests of a web server run it in such a copy, or start themselves as their server.
        assert!(!django("python", 20_010).only_runs(&Program { is_copy: true, ..django("python", 20_010) }));
        let tests = || program("/usr/bin/node", "node e2e.js");
        assert!(!tests().only_runs(&tests()));
    }

    /// A process with a number that does not exist, so that nobody finds its program.
    fn process(name: &str, terminal: Option<u32>) -> Process {
        Process { pid: 0x3fff_ff00, parent: 1, name: name.into(), terminal, started: 0, is_copy: false }
    }

    #[test]
    fn what_leaves_a_server_or_a_connection_behind_matters_in_a_terminal() {
        for name in ["adb", "ssh"] {
            let is_overlooked = [None, Some(1)].map(|terminal| is_bystander(&process(name, terminal), Path::new("/x")));
            assert_eq!(is_overlooked, [true, false], "{name}");
        }
    }

    /// macOS does not tell the file after an update has deleted it.
    #[test]
    fn a_bystander_is_known_although_its_file_is_gone() {
        assert!(is_bystander(&process("tmux", Some(1)), Path::new("/x")));
    }

    #[test]
    fn what_an_editor_runs_does_not_count_if_we_were_started_in_its_terminal() {
        let editor = Process { name: "zed".into(), ..procs::ancestors()[0].clone() };
        let guest = |chain: Vec<Process>| Guest { process: chain[0].clone(), chain };
        let needed = [
            vec![process("node", None), editor.clone()],
            vec![process("node", Some(7)), process("zsh", Some(7)), editor],
        ];
        let slot = crate::state::testing::slot("shop-1");
        assert_eq!(needed.map(|chain| guest(chain).is_needed(&slot)), [Some(false), Some(true)]);
    }

    #[test]
    fn the_first_word_of_a_name_leaves_out_descriptions() {
        let names = ["-zsh", "tmux: server", "Code Helper (Plugin)", "PowerShell.EXE"].map(first_word);
        assert_eq!(names, ["zsh", "tmux", "code", "powershell"]);
    }

    #[test]
    fn a_name_that_linux_has_cut_is_known() {
        assert!(is_in(&BYSTANDERS, "gnome-terminal-") && is_in(&BYSTANDERS, "wezterm-mux-ser"));
        assert!(!is_in(&BYSTANDERS, "gnome") && !is_in(&BYSTANDERS, "wezterm-mux-serial"));
    }

    #[test]
    fn a_shell_waits_unless_it_has_something_to_do() {
        let waits = |line: &str| order_to_shell(&words(line)).is_none();
        let waiting = [
            "-zsh",
            "/bin/bash --init-file /x/shell-integration.sh -i",
            "bash --rcfile /dev/fd/63 -o posix",
            "fish --init-command prompt",
            "/usr/bin/fish -C prompt",
            "nu --execute prompt",
            "pwsh -NoLogo -NoExit -Command prompt",
            "pwsh -WorkingDirectory C:/shop",
            "powershell.exe -ExecutionPolicy Bypass",
            "cmd.exe /E:ON /K vars.bat",
        ];
        assert_eq!(waiting.map(waits), [true; 10]);
        let busy = [
            "bash release.sh",
            "/bin/sh -ex ./release.sh",
            "bash -C release.sh",
            "zsh -ic make",
            "fish -C prompt release.fish",
            "pwsh -ep bypass -File x.ps1",
            "cmd /e:on /c x.bat",
        ];
        assert_eq!(busy.map(waits), [false; 7]);
    }

    #[test]
    fn only_the_first_programs_are_named() {
        let process = |pid| Process { pid, ..process("cc", None) };
        // Numbers of processes that do not exist, so that nobody looks for their program.
        let processes: Vec<Process> = (0x3fff_ff00..0x3fff_ff06).map(process).collect();
        assert!(names(&processes).ends_with("(pid 1073741571), 2 more"), "{}", names(&processes));
    }
}
