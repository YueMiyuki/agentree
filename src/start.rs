//! Finds the development servers of a project, the ports they use, and how to start them on others.
//!
//! Most servers do not read their port from `.env` files, and many ignore the variable `PORT` too. What
//! works for nearly all of them is a flag that is added to the project's script. If the script has a port already,
//! some programs take the last one. For the others, the command in the script is used with another port.

use crate::git::to_git;
use crate::index::Index;
use crate::path::from_git;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// Reading more packages than this would be slow, and nobody runs that many servers.
const PACKAGE_LIMIT: usize = 300;

/// Scripts for development, best first.
const DEVELOPMENT: [&str; 3] = ["dev", "start:dev", "develop"];

/// Scripts that start a development server in projects that have none of those.
const OTHERS: [&str; 2] = ["serve", "start"];

/// Words that may stand before the name of the program.
const PREFIXES: [&str; 11] =
    ["cross-env", "cross-env-shell", "env", "npx", "bunx", "bun", "pnpm", "exec", "yarn", "dotenv", "run"];

/// Stands for the port in a command.
const GAP: &str = "{port}";

/// How a server learns its port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// From a flag, and from the last one if there are several.
    Flag(&'static str),
    /// From a flag that must not be there twice.
    SingleFlag(&'static str),
    /// From the variable `PORT` only.
    Variable,
}

/// A program that serves a project during development.
struct Program {
    name: &'static str,
    /// Words that start the server; an empty word means that none is needed.
    commands: &'static [&'static str],
    port: u16,
    takes: Takes,
}

const fn program(name: &'static str, commands: &'static [&'static str], port: u16, takes: Takes) -> Program {
    Program { name, commands, port, takes }
}

const PORT: Takes = Takes::Flag("--port");
const ONE_PORT: Takes = Takes::SingleFlag("--port");

const PROGRAMS: [Program; 24] = [
    program(NEXT, &["dev"], 3000, PORT),
    program("vite", &["", "dev", "serve"], 5173, Takes::Flag("--strictPort --port")),
    program("nuxt", &["dev"], 3000, ONE_PORT),
    program("nuxi", &["dev"], 3000, ONE_PORT),
    program("astro", &["dev"], 4321, ONE_PORT),
    program("react-router", &["dev"], 5173, PORT),
    program("remix", &["vite:dev"], 5173, PORT),
    program("react-scripts", &["start"], 3000, Takes::Variable),
    program("ng", &["serve", "s"], 4200, PORT),
    program("rsbuild", &["", "dev"], 3000, ONE_PORT),
    program("rspack", &["dev", "serve"], 8080, ONE_PORT),
    program("webpack", &["serve"], 8080, PORT),
    program("webpack-dev-server", &[""], 8080, PORT),
    program("vue-cli-service", &["serve"], 8080, ONE_PORT),
    program("vinxi", &["dev"], 3000, ONE_PORT),
    program("vitepress", &["dev"], 5173, ONE_PORT),
    program("gatsby", &["develop"], 8000, ONE_PORT),
    program("docusaurus", &["start"], 3000, PORT),
    program("expo", &["", "start"], 8081, PORT),
    program("wrangler", &["dev"], 8787, ONE_PORT),
    program("eleventy", &["--serve"], 8080, ONE_PORT),
    program("parcel", &["", "serve"], 1234, PORT),
    program("storybook", &["dev"], 6006, PORT),
    program("nest", &["start"], 3000, Takes::Variable),
];

/// Whether a program with this name serves projects during development.
pub fn is_server(name: &str) -> bool {
    PROGRAMS.iter().any(|program| program.name == name)
}

/// Programs that take their port from a flag, but also look for the variable `PORT` in `.env` files.
const READERS: [&str; 3] = ["nuxi", "nuxt", "vue-cli-service"];
/// This one takes the variable only from whoever starts it.
const NEXT: &str = "next";

/// Programs that run the code of a project.
const INTERPRETERS: [&str; 5] = ["node", "nodemon", "ts-node", "ts-node-dev", "tsx"];

/// What the packages of a project say about its development.
#[derive(Debug, Default)]
pub struct Development {
    /// Its servers, the main one first.
    pub servers: Vec<Server>,
    /// The directories of packages that seem to start more servers, once for each. Nobody knows their ports.
    pub unknown: Vec<PathBuf>,
    /// Addresses to which the server of Create React App forwards requests, with the paths of the packages.
    pub proxies: Vec<(PathBuf, String)>,
}

/// A development server of the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// Directory of its package, relative to the top of the checkout.
    pub dir: PathBuf,
    /// The port it uses if nobody says otherwise.
    pub port: u16,
    /// Whether that is only what such programs mostly use, because the code of the project decides.
    pub is_guess: bool,
    /// The variable by which the project chooses another port.
    pub variable: Option<String>,
    /// Whether the program does not read the variable from files itself, so that a file may mean another server.
    pub is_variable_unsure: bool,
    /// The command that starts it, with a gap for the port.
    command: String,
}

impl Server {
    /// The command that starts the server on `port`, to be run in its directory.
    pub fn command(&self, port: u16) -> String {
        self.command.replacen(GAP, &port.to_string(), 1)
    }
}

/// Finds out what the project in the checkout at `top` starts for development.
pub fn development(index: &Index, top: &Path) -> Development {
    let mut found = Development::default();
    let mut packages: Vec<PathBuf> = Vec::new();
    for entry in index.entries() {
        let path = index.path(entry);
        let depth = path.iter().filter(|b| **b == b'/').count();
        // Applications live at the top or in directories such as apps/web. Deeper are test fixtures.
        if depth <= 2 && (path == b"package.json" || path.ends_with(b"/package.json")) {
            packages.push(from_git(path).parent().unwrap_or(Path::new("")).to_path_buf());
        }
    }
    packages.sort_by_key(|dir| (dir.components().count(), dir.clone()));
    for dir in packages.into_iter().take(PACKAGE_LIMIT) {
        let text = std::fs::read(top.join(&dir).join("package.json")).unwrap_or_default();
        let package: Value = serde_json::from_slice(&text).unwrap_or_default();
        if let Some(proxy) = package["proxy"].as_str() {
            found.proxies.push((dir.join("package.json"), proxy.to_owned()));
        }
        let Some(scripts) = package["scripts"].as_object() else { continue };
        match from_scripts(scripts, &top.join(&dir), &dir, manager_of(index, &dir)) {
            Some(server) => found.servers.push(server),
            None => found.unknown.extend(std::iter::repeat_n(dir, unknown_servers(scripts))),
        }
    }
    found.servers.extend(django(index));
    found.servers.extend(rails(index));
    found
}

/// Whether a name means a script of the project or a program of a package to those who are in the first of these
/// directories. The others are above it.
pub fn has_script(name: &str, dirs: &[PathBuf]) -> bool {
    let text = dirs.iter().find_map(|dir| std::fs::read(dir.join("package.json")).ok()).unwrap_or_default();
    let package: Value = serde_json::from_slice(&text).unwrap_or_default();
    package["scripts"][name].is_string() || dirs.iter().any(|dir| dir.join("node_modules/.bin").join(name).is_file())
}

/// The text of a script. Empty if there is none.
fn script_of<'a>(scripts: &'a Map<String, Value>, name: &str) -> &'a str {
    scripts.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// The last command of a script. Flags that are added to the script become part of it.
fn last_command(script: &str) -> &str {
    script.rsplit("&&").next().and_then(|rest| rest.rsplit(';').next()).unwrap_or_default()
}

/// How many servers the script for development seems to start whose ports nobody knows: one if the script, or one that it
/// calls, runs code of the project.
fn unknown_servers(scripts: &Map<String, Value>) -> usize {
    let Some(name) = for_development(scripts) else { return 0 };
    let is_separator = |c: char| c.is_whitespace() || matches!(c, '"' | '\'');
    let runs_code = |command: &str| {
        // Bun also calls the scripts of other packages.
        let has_file = command.contains(".ts") || command.contains(".js");
        let is_interpreter = |word: &str| INTERPRETERS.contains(&word) || word == "bun" && has_file;
        !command.contains("build") && command.split(is_separator).any(is_interpreter)
    };
    let command = last_command(script_of(scripts, followed(scripts, name)));
    let has = |words: &[&str]| command.split(is_separator).any(|word| words.contains(&word));
    // Of programs that run side by side, each could be a server.
    if has(&["&", "concurrently", "run-p"]) || has(&["npm-run-all"]) && has(&["-p", "--parallel"]) {
        return 2;
    }
    let calls_code = || command.split(is_separator).any(|word| runs_code(last_command(script_of(scripts, word))));
    usize::from(runs_code(command) || calls_code())
}

/// The name of the script for development, if there is one.
fn for_development(scripts: &Map<String, Value>) -> Option<&'static &'static str> {
    DEVELOPMENT.iter().find(|name| scripts.contains_key(**name))
}

/// The names of the scripts that may start the server of a package for development, best first.
fn candidates(scripts: &Map<String, Value>) -> impl Iterator<Item = &str> {
    // Beside a script for development, even one that we do not understand, the others serve what was built before.
    for_development(scripts).map_or(&OTHERS[..], std::slice::from_ref).iter().map(|name| followed(scripts, name))
}

/// The script that does the work if somebody runs the one with this name. Some only call another one.
fn followed<'a>(scripts: &'a Map<String, Value>, mut name: &'a str) -> &'a str {
    // They could call each other in a circle.
    for _ in 0..3 {
        let words: Vec<&str> = script_of(scripts, name).split_whitespace().collect();
        let (["npm" | "yarn" | "pnpm" | "bun", "run", called] | ["npm" | "yarn" | "pnpm" | "bun", called]) = words[..]
        else {
            break;
        };
        // What comes first would be left out.
        if !scripts.contains_key(called) || scripts.contains_key(&format!("pre{name}")) {
            break;
        }
        name = called;
    }
    name
}

/// The package manager that a directory uses, from the nearest lockfile.
fn manager_of(index: &Index, dir: &Path) -> &'static str {
    const LOCKFILES: [(&str, &str); 5] = [
        ("pnpm-lock.yaml", "pnpm"),
        ("yarn.lock", "yarn"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("package-lock.json", "npm"),
    ];
    dir.ancestors()
        .find_map(|dir| LOCKFILES.iter().find(|(file, _)| index.find(&to_git(&dir.join(file))).is_some()))
        .map_or("npm", |(_, manager)| manager)
}

/// The server that the scripts of a package start. `package` is its directory, and `dir` the same relative to the top.
fn from_scripts(scripts: &Map<String, Value>, package: &Path, dir: &Path, manager: &str) -> Option<Server> {
    let (name, script) = candidates(scripts).find_map(|name| Some((name, Script::read(script_of(scripts, name))?)))?;

    let (flag, assignment) = (script.flag(), script.assignment());
    let own = match script.program.takes {
        Takes::Flag(_) => None,
        Takes::SingleFlag(_) => flag,
        Takes::Variable => assignment,
    };
    let command = match own {
        // Without the steps that come first, the server might show something old.
        Some(_) if script.has_steps || scripts.contains_key(&format!("pre{name}")) => return None,
        Some(place) => script.with_gap(place, manager)?,
        None => command_with_gap(script.program.takes, manager, name),
    };
    let from_script = flag.or(assignment).map(|(at, start)| port_in(&script.words[at][start..]));
    let from_config = || if script.program.port == 5173 { port_in_vite_config(package) } else { None };
    let (variable, port) = from_script.or_else(from_config).unwrap_or_default();
    let is_open = variable.is_none() && port.is_none();
    let is_reader = script.program.takes == Takes::Variable || READERS.contains(&script.program.name);
    let is_variable_unsure = is_open && script.program.name == NEXT;
    Some(Server {
        dir: dir.to_path_buf(),
        port: port.unwrap_or(script.program.port),
        is_guess: script.program.takes == Takes::Variable && port.is_none(),
        variable: variable.or_else(|| (is_open && is_reader || is_variable_unsure).then(|| "PORT".to_owned())),
        is_variable_unsure,
        command,
    })
}

/// The command that runs a script of a package, with a gap for the port of its server.
fn command_with_gap(takes: Takes, manager: &str, script: &str) -> String {
    let run = match (manager, script) {
        ("npm", "start") => "npm start".to_owned(),
        ("npm" | "bun", _) => format!("{manager} run {script}"),
        _ => format!("{manager} {script}"),
    };
    match takes {
        // npm keeps flags for itself unless they come after two dashes.
        Takes::Flag(flag) | Takes::SingleFlag(flag) if manager == "npm" => format!("{run} -- {flag} {GAP}"),
        Takes::Flag(flag) | Takes::SingleFlag(flag) => format!("{run} {flag} {GAP}"),
        // Git Bash would take the option of cmd for a path.
        Takes::Variable if cfg!(windows) && std::env::var_os("MSYSTEM").is_none() => {
            format!("cmd /c \"set PORT={GAP}&& {run}\"")
        }
        Takes::Variable => format!("PORT={GAP} {run}"),
    }
}

/// A script that ends by starting a server.
struct Script<'a> {
    program: &'static Program,
    /// The last command.
    words: Vec<&'a str>,
    /// The position of the program in it.
    at: usize,
    /// Whether the script does something else before that.
    has_steps: bool,
}

impl<'a> Script<'a> {
    /// Returns nothing for a script that does not end with a server that we know, or that starts several programs.
    fn read(text: &'a str) -> Option<Self> {
        let last = last_command(text);
        let steps = &text[..text.len() - last.len()];
        let words: Vec<&str> = last.split_whitespace().collect();
        // `dotenv -e .env -- next dev`, and `doppler run -- next dev`.
        let start = words.iter().position(|word| *word == "--").map_or(0, |at| at + 1);
        if words[start..].iter().any(|word| matches!(*word, "&" | "|" | "||")) {
            return None;
        }
        let is_prefix = |word: &&str| is_assignment(word) || word.starts_with('-') || PREFIXES.contains(word);
        let at = start + words[start..].iter().position(|word| !is_prefix(word))?;
        let name = words[at].rsplit(['/', '\\']).next()?;
        let mut rest = words[at + 1..].iter();
        let first = rest.find(|word| !word.starts_with('-') || **word == "--serve").copied().unwrap_or_default();
        let program = PROGRAMS.iter().find(|program| {
            let is_directory =
                program.commands.contains(&"") && (first.contains(['/', '.']) || first.parse::<u16>().is_ok());
            program.name == name && (program.commands.contains(&first) || is_directory)
        })?;
        // What is set in the script itself wins over the variable that we set for it.
        if program.takes == Takes::Variable && steps.contains("PORT=") {
            return None;
        }
        Some(Self { program, words, at, has_steps: !steps.is_empty() })
    }

    /// The place of a port behind the name of the program: the position of the word, and that of the port in it.
    fn flag(&self) -> Option<(usize, usize)> {
        let mut words = self.words.iter().enumerate().skip(self.at);
        words.find_map(|(at, word)| match *word {
            "--port" | "-p" if at + 1 < self.words.len() => Some((at + 1, 0)),
            word => ["--port=", "-p="].iter().find(|flag| word.starts_with(**flag)).map(|flag| (at, flag.len())),
        })
    }

    /// The place of a port that is set as a variable for the program.
    fn assignment(&self) -> Option<(usize, usize)> {
        self.words[..self.at].iter().position(|word| word.starts_with("PORT=")).map(|at| (at, "PORT=".len()))
    }

    /// The last command as it can be run outside of the script, with a gap in place of a port.
    fn with_gap(&self, (at, start): (usize, usize), manager: &str) -> Option<String> {
        let first = self.words.iter().position(|word| !is_assignment(word))?;
        let runner = match self.words[first] {
            "npx" | "pnpm" | "yarn" | "bun" | "bunx" => None,
            word if first == self.at && word.contains('/') => None,
            word if first == self.at || word.starts_with("cross-env") => Some(match manager {
                // Without this flag it downloads what is not there.
                "npm" => "npx --no-install",
                "pnpm" => "pnpm exec",
                "bun" => "bun run",
                _ => "yarn run",
            }),
            _ => return None,
        };
        let port = format!("{}{GAP}", &self.words[at][..start]);
        let mut words = self.words.clone();
        words[at] = &port;
        words.splice(first..first, runner);
        Some(words.join(" "))
    }
}

/// Whether a word of a command sets a variable.
fn is_assignment(word: &str) -> bool {
    word.contains('=') && !word.starts_with('-')
}

/// The variable and the number in the place of a port, such as `${WEB_PORT:-3000}` or `Number(process.env.PORT) || 3000`.
fn port_in(text: &str) -> (Option<String>, Option<u16>) {
    let words = || text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    let is_variable = |word: &&str| word.contains("PORT") && !word.contains(|c: char| c.is_ascii_lowercase());
    let number = words().find_map(|word| word.parse().ok().filter(|port| *port > 0));
    (words().find(is_variable).map(str::to_owned), number)
}

/// Looks for `port: 3000` in the configuration of Vite.
fn port_in_vite_config(package: &Path) -> Option<(Option<String>, Option<u16>)> {
    let text = ["ts", "js", "mts", "mjs"]
        .iter()
        .find_map(|extension| std::fs::read_to_string(package.join(format!("vite.config.{extension}"))).ok())?;
    let (_, after) = text.split_once("server")?;
    let (_, after) = after.split_once("port:")?;
    let mut depth = 0;
    let is_end = |c: char| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        depth < 0 || depth == 0 && matches!(c, ',' | '\n' | '}')
    };
    Some(port_in(&after[..after.find(is_end).unwrap_or(after.len())]))
}

fn django(index: &Index) -> Option<Server> {
    index.find(b"manage.py")?;
    let runner = if index.find(b"uv.lock").is_some() {
        "uv run "
    } else if index.find(b"poetry.lock").is_some() {
        "poetry run "
    } else {
        ""
    };
    Some(Server {
        dir: PathBuf::new(),
        port: 8000,
        is_guess: false,
        variable: None,
        is_variable_unsure: false,
        command: format!("{runner}python manage.py runserver {GAP}"),
    })
}

fn rails(index: &Index) -> Option<Server> {
    index.find(b"bin/rails")?;
    Some(Server {
        dir: PathBuf::new(),
        port: 3000,
        is_guess: false,
        // Its configuration of Puma asks for it.
        variable: Some("PORT".to_owned()),
        is_variable_unsure: false,
        command: format!("bin/rails server -p {GAP}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Repo;
    use crate::git::testing::repo;

    /// Start commands on port 20010, and original ports, of the servers in a project.
    fn found(files: &[(&str, &str)]) -> Vec<(String, u16)> {
        let dir = repo(files);
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        let servers = development(&index, dir.path()).servers;
        servers.iter().map(|server| (server.command(20_010), server.port)).collect()
    }

    fn script(script: &str) -> Vec<(String, u16)> {
        found(&[("package.json", &format!(r#"{{"scripts": {{"dev": "{script}"}}}}"#)), ("pnpm-lock.yaml", "")])
    }

    #[test]
    fn a_plain_script_gets_a_port_flag() {
        assert_eq!(script("next dev --turbopack"), [("pnpm dev --port 20010".to_owned(), 3000)]);
    }

    #[test]
    fn the_port_in_a_script_is_the_original_port() {
        for flags in ["-p 3777", "--port 3777", "--port=3777"] {
            assert_eq!(script(&format!("next dev {flags}")), [("pnpm dev --port 20010".to_owned(), 3777)], "{flags}");
        }
    }

    #[test]
    fn words_before_the_program_are_skipped() {
        for prefix in
            ["prisma generate && ", "NODE_ENV=x ", "cross-env A=b ", "dotenv -e .env -- ", "doppler run -- ", "npx "]
        {
            assert_eq!(script(&format!("{prefix}next dev")).len(), 1, "{prefix}");
        }
    }

    #[test]
    fn a_script_belongs_to_the_next_package_and_a_program_to_all_below() {
        let dir = repo(&[
            ("package.json", r#"{"scripts": {"e2e": "turbo e2e"}}"#),
            ("node_modules/.bin/vite", ""),
            ("web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("web/e2e.ts", ""),
        ]);
        let dirs = ["web/src", "web", ""].map(|name| dir.path().join(name));
        assert_eq!(["dev", "vite", "e2e", "."].map(|name| has_script(name, &dirs)), [true, true, false, false]);
    }

    #[test]
    fn a_script_that_starts_several_programs_is_not_recognized() {
        for text in ["next dev & node api.js", "turbo dev", "concurrently 'next dev' 'node api.js'", "next build"] {
            assert_eq!(script(text), [], "{text}");
        }
    }

    #[test]
    fn vite_must_not_fall_back_to_another_port() {
        assert_eq!(script("vite"), [("pnpm dev --strictPort --port 20010".to_owned(), 5173)]);
    }

    #[test]
    fn vite_takes_its_port_from_its_configuration() {
        for (port, variable, number) in [
            ("3100 } }", None, 3100),
            ("3100, hmr: { port: 3200 } } }", None, 3100),
            ("Number(loadEnv(mode, '.', '').VITE_PORT) } }", Some("VITE_PORT"), 5173),
            ("parseInt(\n    process.env.WEB_PORT || '3100',\n    10,\n  ),\n  open: true } }", Some("WEB_PORT"), 3100),
        ] {
            let config = format!("export default {{ server: {{ port: {port}");
            let dir = repo(&[("package.json", r#"{"scripts": {"dev": "vite --host"}}"#), ("vite.config.ts", &config)]);
            let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
            let server = &development(&index, dir.path()).servers[0];
            assert_eq!((server.variable.as_deref(), server.port), (variable, number), "{port}");
            assert_eq!(server.command(20_010), "npm run dev -- --strictPort --port 20010");
        }
    }

    #[test]
    fn create_react_app_gets_its_port_by_a_variable() {
        let files = [("package.json", r#"{"scripts": {"start": "react-scripts start"}}"#)];
        let is_cmd = cfg!(windows) && std::env::var_os("MSYSTEM").is_none();
        let command = if is_cmd { "cmd /c \"set PORT=20010&& npm start\"" } else { "PORT=20010 npm start" };
        assert_eq!(found(&files), [(command.to_owned(), 3000)]);
    }

    #[test]
    fn a_server_for_the_last_build_is_not_one_for_development() {
        for dev in ["", r#""dev": "convex dev --start 'next dev'", "#, r#""dev": "turbo dev", "#] {
            let package = format!(r#"{{"scripts": {{{dev}"start": "next start"}}}}"#);
            assert_eq!(found(&[("package.json", &package)]), [], "{dev}");
        }
    }

    #[test]
    fn a_script_that_only_calls_another_one_starts_the_same_server() {
        let found = |scripts: &str| found(&[("package.json", &format!(r#"{{"scripts": {{{scripts}}}}}"#))]);
        let nest = command_with_gap(Takes::Variable, "npm", "start:dev").replace(GAP, "20010");
        assert_eq!(found(r#""dev": "npm run start:dev", "start:dev": "nest start --watch""#), [(nest, 3000)]);
        for call in ["npm start", "yarn start", "pnpm run start", "bun run start"] {
            let command = "npm start -- --strictPort --port 20010".to_owned();
            assert_eq!(found(&format!(r#""dev": "{call}", "start": "vite""#)), [(command, 5173)], "{call}");
        }
        assert_eq!(found(r#""dev": "npm start", "start": "npm run dev""#), []);
        // Nobody would do what has to come first.
        assert_eq!(found(r#""predev": "prisma generate", "dev": "npm start", "start": "vite""#), []);
    }

    #[test]
    fn a_script_that_runs_code_of_the_project_may_start_a_server_with_an_unknown_port() {
        let unknown = |script: &str| {
            let text = format!(r#"{{"scripts": {{"dev": "{script}", "server": "nodemon server"}}}}"#);
            let dir = repo(&[("package.json", &text)]);
            let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
            development(&index, dir.path()).unknown.len()
        };
        for script in ["tsc && node .", "bun run --hot src/index.ts", "npm-run-all build server"] {
            assert_eq!(unknown(script), 1, "{script}");
        }
        for script in ["node esbuild.js --watch", "bun --filter '*' dev", "turbo run dev --parallel", "vite"] {
            assert_eq!(unknown(script), 0, "{script}");
        }
        // Each of these programs may take the port that is meant for another one.
        for script in ["concurrently 'next dev' 'npm run server'", "run-p dev:*", "npm-run-all -p a b", "node . & vite"]
        {
            assert_eq!(unknown(script), 2, "{script}");
        }
    }

    #[test]
    fn other_scripts_count_only_without_one_for_development() {
        let vue = r#""serve": "vue-cli-service serve""#;
        let ports = |scripts: &str| {
            let package = format!(r#"{{"scripts": {{{scripts}}}}}"#);
            found(&[("package.json", &package)]).into_iter().map(|(_, port)| port).collect::<Vec<_>>()
        };
        assert_eq!([ports(vue), ports(&format!(r#""dev": "turbo dev", {vue}"#))], [vec![8080], vec![]]);
        // Many command line tools are started in this way.
        let dir = repo(&[("package.json", r#"{"scripts": {"start": "node dist/cli.js"}}"#)]);
        let index = Repo::find(dir.path()).unwrap().index_of(dir.path()).unwrap();
        assert!(development(&index, dir.path()).unknown.is_empty());
    }

    #[test]
    fn a_port_in_a_script_is_exchanged_if_the_program_does_not_take_two() {
        for (text, command) in [
            ("astro dev --port 4399 --host", "pnpm exec astro dev --port 20010 --host"),
            ("eleventy --serve --port=8099", "pnpm exec eleventy --serve --port=20010"),
            ("npx wrangler dev --port 8799", "npx wrangler dev --port 20010"),
            ("PORT=3006 react-scripts start", "PORT=20010 pnpm exec react-scripts start"),
            ("cross-env A=b PORT=3006 react-scripts start", "pnpm exec cross-env A=b PORT=20010 react-scripts start"),
        ] {
            assert_eq!(script(text)[0].0, command);
        }
    }

    #[test]
    fn each_package_manager_runs_a_program_in_its_own_way() {
        let package = ("package.json", r#"{"scripts": {"dev": "astro dev --port 4399"}}"#);
        for (lockfile, runner) in
            [("package-lock.json", "npx --no-install"), ("yarn.lock", "yarn run"), ("bun.lock", "bun run")]
        {
            assert_eq!(found(&[package, (lockfile, "")])[0].0, format!("{runner} astro dev --port 20010"));
        }
    }

    #[test]
    fn a_server_whose_command_would_leave_something_out_is_not_found() {
        for text in [
            "astro check && astro dev --port 4399",
            "dotenv -e .env -- astro dev --port 4399",
            "export PORT=3006 && react-scripts start",
        ] {
            assert_eq!(script(text), [], "{text}");
        }
        let package = r#"{"scripts": {"predev": "astro sync", "dev": "astro dev --port 4399"}}"#;
        assert_eq!(found(&[("package.json", package)]), []);
    }

    #[test]
    fn a_port_can_be_a_number_or_a_variable_or_both() {
        for (text, variable, port) in [
            ("3000", None, Some(3000)),
            ("\"$WEB_PORT\"", Some("WEB_PORT"), None),
            ("${PORT:-3000}", Some("PORT"), Some(3000)),
            (" Number(process.env.VITE_PORT) || 3100", Some("VITE_PORT"), Some(3100)),
            (" Number(loadEnv(mode, '.', '').VITE_PORT) } }))", Some("VITE_PORT"), None),
        ] {
            assert_eq!(port_in(text), (variable.map(str::to_owned), port), "{text}");
        }
    }

    #[test]
    fn applications_of_a_monorepo_are_found_but_not_fixtures() {
        let next = r#"{"scripts": {"dev": "next dev"}}"#;
        let files = [
            ("package.json", r#"{"scripts": {"dev": "turbo dev"}}"#),
            ("apps/web/package.json", next),
            ("apps/web/test/fixture/package.json", next),
            ("yarn.lock", ""),
        ];
        assert_eq!(found(&files), [("yarn dev --port 20010".to_owned(), 3000)]);
    }

    #[test]
    fn django_takes_the_port_as_an_argument() {
        assert_eq!(
            found(&[("manage.py", ""), ("uv.lock", "")]),
            [("uv run python manage.py runserver 20010".to_owned(), 8000)]
        );
    }
}
