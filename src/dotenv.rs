//! Reads and rewrites environment files such as `.env.local`.
//!
//! Only values that name something an environment must have for itself are changed: ports of the
//! project's own servers and local databases. Every other byte stays as it is.

use crate::db::redis;
use crate::roles::{POSTGRES, REDIS, Role, Service, Services, hosts, is_here, role_of, store_at, store_named};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, UdpSocket};
use std::ops::Range;
use std::path::Path;

/// Names and values. References to other variables are resolved.
pub type Variables = BTreeMap<String, String>;

/// `NAME=value` in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub name: String,
    /// Position of the value in the text, without quotes.
    pub value: Range<usize>,
}

/// Ports by which other programs are found. A project that mentions one uses that program, which all
/// environments share.
const SERVICE_PORTS: [u16; 45] = [
    21, 22, 25, 53, 80, 110, 143, 389, 443, 465, 587, 636, 993, 1025, 1433, 1521, 2181, 2375, 2379, 3306, 3307, 4222,
    4317, 4318, 4566, 5432, 5433, 5672, 6333, 6379, 6380, 7233, 7687, 7700, 8025, 8123, 9042, 9092, 9200, 9300, 11211,
    11434, 15672, 27017, 54322,
];

/// Words in the names of variables that do not hold the port of one of the project's servers, but that of a shared
/// program or the limit of a range. The names of services with data count as well.
const SERVICE_WORDS: [&str; 24] = [
    "CACHE",
    "CONSUL",
    "DATABASE",
    "DB",
    "DEBUG",
    "ETCD",
    "FTP",
    "INSPECT",
    "KEYCLOAK",
    "LDAP",
    "LOCALSTACK",
    "MAIL",
    "MAILHOG",
    "MAILPIT",
    "MAX",
    "MEMCACHED",
    "MIN",
    "MINIO",
    "MQTT",
    "RANGE",
    "S3",
    "SMTP",
    "TYPESENSE",
    "VAULT",
];

const LOCAL_HOSTS: [&str; 10] = [
    "localhost",
    "127.0.0.1",
    "0.0.0.0",
    "::1",
    "[::1]",
    "::",
    "[::]",
    "host.docker.internal",
    // Emulators of Android have these two for the machine on which they run.
    "10.0.2.2",
    "10.0.3.2",
];

/// A local Postgres database that a file refers to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Postgres {
    /// Host name or address, or the directory of a Unix socket.
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: String,
}

impl Postgres {
    /// Whether two addresses mean the same database. Both are on this machine, which has several names.
    pub fn is_same_database(&self, other: &Self) -> bool {
        (self.port, &self.database) == (other.port, &other.database)
    }
}

/// A numbered database of a Redis server on this machine, by the port of the server.
pub type RedisDatabase = (u16, u32);

/// What to put in place of what.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Changes {
    /// New number of each Redis database.
    #[serde(with = "as_list")]
    pub redis: BTreeMap<RedisDatabase, u32>,
    /// Ports of servers that every checkout runs for itself, whatever kind they are. The new ones are in
    /// `ports`.
    pub servers: BTreeSet<u16>,
    pub ports: BTreeMap<u16, u16>,
    /// New name of each Postgres database, by the port of the server and the name in the main checkout.
    #[serde(with = "as_list")]
    pub databases: BTreeMap<(u16, String), String>,
    /// Databases of other kinds.
    pub other_databases: BTreeMap<String, String>,
}

impl Changes {
    /// The changes that lead back to the text from before.
    pub fn reversed(&self) -> Self {
        Self {
            redis: self.redis.iter().map(|((port, old), new)| ((*port, *new), *old)).collect(),
            servers: self.servers.iter().filter_map(|port| self.ports.get(port)).copied().collect(),
            ports: self.ports.iter().map(|(old, new)| (*new, *old)).collect(),
            databases: self.databases.iter().map(|((port, old), new)| ((*port, new.clone()), old.clone())).collect(),
            other_databases: self.other_databases.iter().map(|(old, new)| (new.clone(), old.clone())).collect(),
        }
    }

    /// Adds that names of copies lead back on the ports in a text as well: somebody may have corrected the port of a server
    /// there. The name of a copy is unique.
    pub fn undo_on_ports_in(&mut self, text: &str) {
        for (found, _) in databases(&variables(text)).into_values() {
            let original = self.databases.iter().find(|((_, name), _)| *name == found.database);
            let original = original.map(|(_, original)| original.clone());
            self.databases.extend(original.map(|original| ((found.port, found.database), original)));
        }
    }

    /// Changes for everything on this machine to which variables lead. What takes its place has no meaning.
    pub fn of_all(variables: &Variables) -> Self {
        let mut ports = Ports::default();
        ports.add(variables);
        let ports = ports.own.into_iter().chain(ports.mentioned);
        let redis = redis_databases(variables).into_iter().map(|(server, number)| (server.port, number));
        let databases = databases(variables).into_values().map(|(database, _)| (database.port, database.database));
        Self {
            redis: redis.map(|database| (database, u32::MAX)).collect(),
            ports: ports.map(|(port, _)| (port, 0)).collect(),
            // To a name that comes from another variable, the text can only add something.
            databases: databases.map(|database| (database.clone(), database.1 + "_")).collect(),
            ..Self::default()
        }
    }

    /// Adds changes, which count if there are others for the same.
    pub fn add(&mut self, more: Self) {
        self.redis.extend(more.redis);
        self.servers.extend(more.servers);
        self.ports.extend(more.ports);
        self.databases.extend(more.databases);
        self.other_databases.extend(more.other_databases);
    }
}

/// Writes a map as a list of pairs, because JSON has only text as keys.
mod as_list {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &BTreeMap<K, V>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        to.collect_seq(map)
    }

    pub fn deserialize<'de, K, V, D>(from: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Ord,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Vec::<(K, V)>::deserialize(from).map(|pairs| pairs.into_iter().collect())
    }
}

/// Words in the names of files that are only samples.
pub const SAMPLES: [&str; 6] = ["example", "sample", "template", "dist", "defaults", "schema"];

/// Whether a file name is that of an environment file with real values.
pub fn is_env_file(name: &str) -> bool {
    let is_env = matches!(name, ".env" | ".envrc" | ".flaskenv" | ".dev.vars")
        || name.starts_with(".env.")
        || name.starts_with(".dev.vars.")
        || name.ends_with(".env");
    is_env && !SAMPLES.iter().any(|word| name.contains(word))
}

/// Whether people make an environment file from a file with this name.
pub fn is_sample(name: &str) -> bool {
    name.contains("env") && SAMPLES.iter().any(|word| name.contains(word))
}

/// Finds all assignments in the text of an environment file.
pub fn assignments(text: &str) -> Vec<Assignment> {
    let mut found = Vec::new();
    // Editors on Windows put a mark in front of the text.
    let mut at = text.len() - text.trim_start_matches('\u{feff}').len();
    // Only shells read on behind a value: `export A=1 B=2; export C=3`, or `A=1; export A`.
    let mut is_for_shells = false;
    while at < text.len() {
        let line_end = text[at..].find('\n').map_or(text.len(), |n| at + n);
        let Some((name, start, is_exported)) = split_name(&text[at..line_end]) else {
            (at, is_for_shells) = (line_end + 1, false);
            continue;
        };
        let start = at + start;
        let behind = text[start..line_end].split_once("; export ").map_or("", |(_, names)| names);
        is_for_shells |= is_exported || behind.split_whitespace().any(|other| other == name);
        let rest = &text[start..];
        let (value, end) = match rest.chars().next() {
            Some(quote @ ('"' | '\'' | '`')) => {
                // A quoted value may span lines.
                let Some(length) = closing_quote(&rest[1..], quote) else {
                    (at, is_for_shells) = (line_end + 1, false);
                    continue;
                };
                let end = start + 1 + length;
                (start + 1..end, end + 1)
            }
            _ => {
                let bare = &text[start..line_end];
                let is_comment = |at: &usize| text[..start + at].ends_with(char::is_whitespace);
                let end = if is_for_shells {
                    // Not only shells read such files, and for all others `Host=a;Port=1` is one value.
                    let word = bare.split(char::is_whitespace).next().unwrap_or_default();
                    Some(word.strip_suffix(";export").unwrap_or(word).trim_end_matches(';').len())
                } else {
                    bare.match_indices('#').map(|(at, _)| at).find(is_comment)
                };
                let end = start + bare[..end.unwrap_or(bare.len())].trim_end().len();
                (start..end, end)
            }
        };
        found.push(Assignment { name: name.to_owned(), value });
        at = if is_for_shells { end } else { text[end..].find('\n').map_or(text.len(), |n| end + n + 1) };
    }
    found
}

/// Splits `export NAME = value` into the name and the position of the value. Also tells whether it is exported.
fn split_name(line: &str) -> Option<(&str, usize, bool)> {
    let equals = line.find('=')?;
    let left = line[..equals].trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ';' | '&')).trim_end();
    let exported = left.strip_prefix("export").filter(|rest| rest.starts_with(char::is_whitespace));
    let name = exported.map_or(left, str::trim_start);
    let is_name = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    let right = &line[equals + 1..];
    is_name.then(|| (name, equals + 1 + (right.len() - right.trim_start().len()), exported.is_some()))
}

/// The reference to another variable at the beginning of a text: `$NAME`, `${NAME}` or `${NAME:-default}`. Returns the
/// name, the default and the length.
fn reference(text: &str) -> Option<(&str, Option<&str>, usize)> {
    let split = |text: &'_ str| text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len());
    let rest = text.strip_prefix('$')?;
    let Some(inner) = rest.strip_prefix('{') else {
        let name = &rest[..split(rest)];
        return Some((name, None, 1 + name.len()));
    };
    let (inner, _) = inner.split_once('}')?;
    let (name, rest) = inner.split_at(split(inner));
    let default = rest.strip_prefix(":-").or_else(|| rest.strip_prefix('-'));
    let is_clear = rest.is_empty() || default.is_some_and(|default| !default.contains('$'));
    is_clear.then_some((name, default, inner.len() + 3))
}

/// Longest value in which references are resolved. A few variables that refer to each other could fill the memory.
const LONGEST: usize = 4096;

/// How often references in some texts are followed, because they may lead to others.
fn steps(texts: &[&str]) -> Range<usize> {
    0..if texts.iter().any(|text| text.contains('$')) { 3 } else { 0 }
}

/// A variable that all programs of a user have in common, so that files rely on it.
fn of_the_user(name: &str) -> Option<String> {
    ["HOME", "LOGNAME", "USER"].contains(&name).then(|| std::env::var(name).ok())?
}

/// A value as programs get it, with the values of other variables in place of references.
struct Expanded {
    value: String,
    /// Where each byte of `value` is in the file, and where the value ends. `None` for what another variable contributes.
    places: Vec<Option<usize>>,
    /// The parts of `value` that other variables contribute, with their names.
    sources: Vec<(Range<usize>, String)>,
}

impl Expanded {
    fn new(text: &str, assignment: &Assignment, known: &Variables) -> Self {
        let mut out = Self { value: String::new(), places: Vec::new(), sources: Vec::new() };
        let Range { start: mut at, end } = assignment.value;
        while at < end {
            let rest = &text[at..end];
            let Some((name, default, length)) = reference(rest) else {
                // The backslash only says that the dollar behind it has no meaning.
                at += usize::from(rest.starts_with("\\$"));
                let length = text[at..end].chars().next().map_or(1, char::len_utf8);
                out.push(&text[at..at + length], Some(at));
                at += length;
                continue;
            };
            // A variable that refers to itself means the one that was there before.
            let value = known.get(name).filter(|_| name != assignment.name).cloned().or_else(|| of_the_user(name));
            match (value.filter(|value| !(value.is_empty() && default.is_some())), default) {
                (Some(value), _) if out.value.len() + value.len() <= LONGEST => {
                    out.sources.push((out.value.len()..out.value.len() + value.len(), name.to_owned()));
                    out.push(&value, None);
                }
                (None, Some(default)) => out.push(default, Some(at + length - 1 - default.len())),
                _ => out.push(&rest[..length], Some(at)),
            }
            at += length;
        }
        out.places.push(Some(end));
        out
    }

    /// Adds a part to the value. `place` is where it begins in the file, if it is written there.
    fn push(&mut self, part: &str, place: Option<usize>) {
        self.value.push_str(part);
        self.places.extend((0..part.len()).map(|n| Some(place? + n)));
    }

    /// Where a part of the value is in the file. `None` if it is not written there.
    fn place(&self, part: &Range<usize>, text: &str) -> Option<Range<usize>> {
        let last = part.end.checked_sub(1).and_then(|last| self.places[last]);
        let end = last.map(|last| last + 1).or(self.places[part.end])?;
        let start = if part.is_empty() { end } else { self.places[part.start]? };
        (text.get(start..end)? == &self.value[part.clone()]).then_some(start..end)
    }
}

/// All assignments in a text with their values. `known` are the variables that they can refer to.
fn expanded(text: &str, known: &Variables) -> Vec<(String, Expanded)> {
    let expand = |assignment: Assignment| {
        let value = Expanded::new(text, &assignment, known);
        (assignment.name, value)
    };
    assignments(text).into_iter().map(expand).collect()
}

/// All variables that a file sets.
pub fn variables(text: &str) -> Variables {
    variables_of_all(&[text])
}

/// All variables that several files set if a program reads them one after the other. A value can refer to a variable in
/// any of them.
pub fn variables_of_all(texts: &[&str]) -> Variables {
    let mut known: Variables = texts.iter().flat_map(|text| as_written(text)).collect();
    for _ in steps(texts) {
        let values = texts.iter().flat_map(|text| expanded(text, &known));
        known = values.map(|(name, expanded)| (name, expanded.value)).collect();
    }
    known
}

/// All variables that a file sets, with their references.
pub fn as_written(text: &str) -> Variables {
    assignments(text).into_iter().map(|a| (a.name, text[a.value].to_owned())).collect()
}

/// The variables that a file sets differently after a change of its text, with what it said before. Those that only refer to
/// one of them are not among them.
pub fn changed(before: &str, after: &str) -> Variables {
    let (mut found, after) = (as_written(before), as_written(after));
    found.retain(|name, value| after.get(name) != Some(value));
    found
}

/// The variables of a file that lead to a server or a database on this machine, or to one that `changes` replace.
pub fn leading(text: &str, changes: &Changes) -> Variables {
    let mut all = changes.clone();
    all.add(Changes::of_all(&variables(text)));
    changed(text, &rewrite(text, &all))
}

/// Some variables of a text, and those that refer to them, also by way of others. `known` are all of the text.
pub fn with_dependents(text: &str, known: &Variables, mut names: BTreeSet<String>) -> BTreeSet<String> {
    for _ in steps(&[text]) {
        let more = expanded(text, known).into_iter();
        let more = more.filter(|(_, expanded)| expanded.sources.iter().any(|(_, source)| names.contains(source)));
        let more: Vec<String> = more.map(|(name, _)| name).collect();
        names.extend(more);
    }
    names
}

/// The variables to which others refer. `known` are all of the text, and `is_wanted` gets the name of the other one and
/// what follows the reference.
pub fn referred(text: &str, known: &Variables, is_wanted: impl Fn(&str, &str) -> bool) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (other, Expanded { value, sources, .. }) in expanded(text, known) {
        let wanted = sources.into_iter().filter(|(part, _)| is_wanted(&other, &value[part.end..]));
        found.extend(wanted.map(|(_, name)| name));
    }
    found
}

/// Whether a value depends on something that is not in the file: another variable, or the output of a command.
pub fn is_incomplete(value: &str) -> bool {
    // A password can contain a dollar, too, but names of variables are usually in capitals.
    value.split('$').skip(1).any(|rest| rest.starts_with(|c: char| c.is_ascii_uppercase() || matches!(c, '{' | '(')))
}

fn closing_quote(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quote == '"' => escaped = true,
            _ if c == quote => return Some(at),
            _ => {}
        }
    }
    None
}

/// `host:port` with a local host inside a value, or the address of a website without a port.
#[derive(Debug, PartialEq, Eq)]
struct Address {
    /// Where the name of the host begins.
    start: usize,
    port: u16,
    /// Empty if nothing says the port, because it is the usual one.
    digits: Range<usize>,
    /// Text before `://`, if any.
    scheme: Option<String>,
}

fn is_host_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']' | ':')
}

/// Whether a host name or an address means this machine.
pub fn is_local(host: &str) -> bool {
    // Telephones know this machine by its address in the local network. Nobody can bind a socket to that of another one.
    let is_ours = |address: IpAddr| UdpSocket::bind((address, 0)).is_ok();
    LOCAL_HOSTS.contains(&host)
        || host.ends_with(".localhost")
        || host.starts_with('/')
        || host.trim_matches(['[', ']']).parse().is_ok_and(is_ours)
}

/// The port that nobody has to say in the address of a website.
fn usual_port(scheme: Option<&str>) -> Option<u16> {
    match scheme {
        Some("http") => Some(80),
        Some("https") => Some(443),
        _ => None,
    }
}

/// Finds local addresses in a value, from the front to the back.
fn addresses(value: &str) -> Vec<Address> {
    let mut found = Vec::new();
    let scheme_before = |start: usize| {
        // The user name and password of a URL stand between the scheme and the host.
        let end = value[..start].rfind("://").filter(|n| {
            let between = &value[n + 3..start];
            between.is_empty() || (between.ends_with('@') && !between.contains(['/', ',', ' ']))
        })?;
        let is_part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | ':' | '.' | '-');
        value[..end].rsplit(|c| !is_part(c)).next().map(str::to_ascii_lowercase)
    };
    for (colon, _) in value.match_indices(':') {
        let digits = value[colon + 1..].find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len() - colon - 1);
        let Ok(port) = value[colon + 1..colon + 1 + digits].parse::<u16>() else {
            continue;
        };
        let before = &value[..colon];
        let host = before.rsplit(|c| !is_host_char(c)).next().unwrap_or_default();
        if !is_local(host) {
            continue;
        }
        let start = colon - host.len();
        found.push(Address { start, port, digits: colon + 1..colon + 1 + digits, scheme: scheme_before(start) });
    }
    for (at, mark) in value.match_indices("://") {
        let start = at + mark.len();
        let end = value[start..].find(|c| !is_host_char(c)).map_or(value.len(), |length| start + length);
        let scheme = scheme_before(start);
        if let Some(port) = usual_port(scheme.as_deref()).filter(|_| is_local(&value[start..end])) {
            found.push(Address { start, port, digits: end..end, scheme });
        }
    }
    found.sort_by_key(|address| address.start);
    found
}

/// Ports of local web servers in any kind of text. Those of well-known services are not among them.
pub fn web_ports(text: &str) -> BTreeSet<u16> {
    let is_wanted = |address: &Address| is_web(address.scheme.as_deref()) && !SERVICE_PORTS.contains(&address.port);
    addresses(text).into_iter().filter(is_wanted).map(|address| address.port).collect()
}

fn is_web(scheme: Option<&str>) -> bool {
    matches!(scheme, None | Some("http" | "https" | "ws" | "wss" | "tcp" | "grpc"))
}

fn words(name: &str) -> impl Iterator<Item = &str> {
    name.split(['_', '.', '-'])
}

/// The port in a variable that one of the project's own servers may use, and whether it does so beyond doubt.
fn own_port(name: &str, value: &str, services: &Services) -> Option<(u16, bool)> {
    let upper = name.to_ascii_uppercase();
    let port = value.parse().ok().filter(|port| *port >= 1024)?;
    if upper == "PORT" {
        return store_at(port).is_none().then_some((port, true));
    }
    let is_named = upper.ends_with("_PORT") || upper.starts_with("PORT_") || upper.ends_with(".PORT");
    let is_shared = words(&upper).any(|word| SERVICE_WORDS.contains(&word)) || store_named(&upper).is_some();
    if !is_named || is_shared || SERVICE_PORTS.contains(&port) {
        return None;
    }
    let Some(service) = services.with(name) else { return Some((port, true)) };
    (is_here(service.host) && !service.is_database()).then(|| (port, !service.has_login()))
}

/// What a set of environment files says about ports.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ports {
    /// Values of variables named `PORT`.
    pub main: BTreeSet<u16>,
    /// Ports that the project's own servers use, including those in `main`, with their variables.
    pub own: BTreeMap<u16, String>,
    /// Ports in addresses of services with data. They can have variables of their own, too.
    pub of_data: BTreeSet<u16>,
    /// Ports that may be those of other servers of the project, with the variable or the file that mentions them.
    pub mentioned: BTreeMap<u16, String>,
    /// Ports in addresses on this machine.
    pub here: BTreeSet<u16>,
    /// All hosts to which variables lead. Some are known only among containers.
    pub hosts: BTreeSet<String>,
    /// Ports without a host and without the name of a database on this machine, with their variables.
    pub published: BTreeMap<u16, String>,
}

impl Ports {
    pub fn add(&mut self, variables: &Variables) {
        let services = Services::of(variables);
        for service in services.iter() {
            let Some(port) = service.port else { continue };
            if service.lone_port().is_some() {
                self.published.extend(service.variable(Role::Port).map(|name| (port, name.to_owned())));
            } else if is_local(service.host) || service.host.is_empty() {
                // Programs that know no host look for the database on this machine.
                self.here.insert(port);
            }
            if service.is_database() && !(service.is_elsewhere && service.host.is_empty()) {
                self.of_data.insert(port);
            }
        }
        self.hosts.extend(hosts(variables).map(str::to_owned));
        for (name, value) in variables {
            match own_port(name, value, &services) {
                Some((port, true)) => {
                    self.own.entry(port).or_insert_with(|| name.clone());
                    if name == "PORT" {
                        self.main.insert(port);
                    }
                }
                Some((port, false)) => {
                    self.mentioned.entry(port).or_insert_with(|| name.clone());
                }
                None => {}
            }
            for port in web_ports(value) {
                self.mentioned.entry(port).or_insert_with(|| name.clone());
            }
            for Address { port, scheme, .. } in addresses(value) {
                self.here.insert(port);
                if scheme.as_deref().and_then(store_named).is_some() {
                    self.of_data.insert(port);
                }
            }
        }
    }
}

/// Decodes `%41` and the like.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |i: usize| bytes.get(i).and_then(|b| char::from(*b).to_digit(16));
        match (bytes[at], hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, _, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Encodes everything that has a meaning in a URL.
fn percent_encode(text: &str) -> String {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    text.bytes()
        .map(|byte| if is_plain(byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") })
        .collect()
}

/// Whether a value is the URL of a Postgres database.
pub fn is_postgres_url(value: &str) -> bool {
    value.split_once("://").is_some_and(|(scheme, _)| store_named(scheme) == Some(POSTGRES))
}

/// Where programs look for Postgres if nobody says it.
fn usual_host(port: u16, password: Option<&String>) -> String {
    let has_socket = |dir: &&str| Path::new(dir).join(format!(".s.PGSQL.{port}")).exists();
    let socket = ["/var/run/postgresql", "/run/postgresql", "/tmp"].into_iter().find(has_socket);
    // At a socket, many servers accept only the user of the system, without asking for a password.
    socket.filter(|_| password.is_none()).unwrap_or("localhost").to_owned()
}

/// Takes apart the URL of a database, and finds the position of the database name.
pub fn database_url(value: &str) -> Option<(Postgres, Range<usize>)> {
    let rest = value.find("://")? + 3;
    let query = value[rest..].find(['?', '#']).map_or(value.len(), |n| rest + n);
    let slash = value[rest..query].find('/').map(|n| rest + n)?;
    let name = slash + 1..query;
    let authority = &value[rest..slash];
    let (login, address) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (user, password) = login.split_once(':').map_or((login, None), |(user, password)| (user, Some(password)));
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port),
        _ => (address, ""),
    };
    let or_parameter = |given: &str, name: &str| {
        let parameters = value.get(query + 1..).unwrap_or_default().split('&');
        let given = Some(given).filter(|given| !given.is_empty());
        given
            .or_else(|| {
                parameters.filter_map(|pair| pair.split_once('=')).find(|(key, _)| *key == name).map(|(_, value)| value)
            })
            .map(percent_decode)
    };
    let database = percent_decode(&value[name.clone()]);
    if database.is_empty() || database.contains('/') || is_incomplete(value) {
        return None;
    }
    let port = or_parameter(port, "port").map_or(Some(5432), |port| port.parse().ok())?;
    let password = or_parameter(password.unwrap_or_default(), "password");
    let host = or_parameter(host, "host").unwrap_or_else(|| usual_host(port, password.as_ref()));
    let host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
    let user = or_parameter(user, "user").unwrap_or_default();
    Some((Postgres { host, port, user, password, database }, name))
}

/// Finds the Postgres databases on this machine that a set of variables refers to. See [`databases_anywhere`].
pub fn databases(variables: &Variables) -> BTreeMap<String, (Postgres, bool)> {
    let mut found = databases_anywhere(variables);
    // This name is in the address that `prisma dev` prints. Its server has one database and gives it to everybody, no matter
    // which name they ask for.
    found.retain(|_, (database, _)| is_local(&database.host) && database.database != "template1");
    found
}

/// Finds the Postgres databases that a set of variables refers to, by the variable with the URL or the name. Also tells
/// whether each is certain. If not, there may be a server of another kind, or none.
pub fn databases_anywhere(variables: &Variables) -> BTreeMap<String, (Postgres, bool)> {
    let services = Services::of(variables);
    let from_url = |(name, value): (&String, &String)| {
        let (mut database, _) = database_url(value).filter(|_| is_postgres_url(value))?;
        // Java programs often have the login in variables beside the URL.
        if database.user.is_empty()
            && let Some(service) = services.with(name)
        {
            database.user = service.user.to_owned();
            database.password = database.password.or_else(|| service.password.map(str::to_owned));
        }
        Some((name.clone(), (database, true)))
    };
    let from_names = |service: &Service| {
        let is_other = service.store().is_some_and(|kind| kind != POSTGRES);
        let is_name = !service.database.is_empty() && !service.database.contains(['$', '/', ':']);
        let is_lost = service.is_elsewhere && service.host.is_empty();
        let port = service.postgres_port().filter(|_| is_name && !is_other && !is_lost)?;
        let password = service.password.map(str::to_owned);
        let host = if service.host.is_empty() { usual_host(port, password.as_ref()) } else { service.host.to_owned() };
        let database =
            Postgres { host, port, user: service.user.to_owned(), password, database: service.database.to_owned() };
        let is_certain = service.has_address() && service.store().is_some() && !service.is_guess;
        Some((service.variable(Role::Database)?.to_owned(), (database, is_certain)))
    };
    services.iter().filter_map(from_names).chain(variables.iter().filter_map(from_url)).collect()
}

/// Takes apart the URL of a Redis database on this machine. The range is what follows the address: a slash and
/// the number, or nothing.
fn redis_url(value: &str) -> Option<(redis::Server, u32, Range<usize>)> {
    let (scheme, _) = value.split_once("://").filter(|(scheme, _)| matches!(*scheme, "redis" | "valkey"))?;
    let start = scheme.len() + 3;
    let query = value[start..].find(['?', '#']).map_or(value.len(), |n| start + n);
    let slash = value[start..query].find('/').map_or(query, |n| start + n);
    let (login, address) = value[start..slash].rsplit_once('@').unwrap_or(("", &value[start..slash]));
    let (user, password) = login.split_once(':').map_or((login, None), |(user, password)| (user, Some(password)));
    let (host, port) =
        address.rsplit_once(':').and_then(|(host, port)| Some((host, port.parse().ok()?))).unwrap_or((address, 6379));
    let number = value[slash..query].trim_matches('/');
    let number = if number.is_empty() { 0 } else { number.parse().ok()? };
    let is_plain = !value[query..].contains("db=") && !address.contains(',') && !is_incomplete(value);
    let server = redis::Server {
        host: host.trim_start_matches('[').trim_end_matches(']').to_owned(),
        port,
        user: percent_decode(user),
        password: password.map(percent_decode),
    };
    (is_plain && is_local(host)).then_some((server, number, slash..query))
}

/// The Redis databases on this machine that a set of variables refers to by URL.
pub fn redis_databases(variables: &Variables) -> Vec<(redis::Server, u32)> {
    let found = variables.values().filter_map(|value| redis_url(value));
    let found: BTreeSet<_> = found.map(|(server, number, _)| (server, number)).collect();
    found.into_iter().collect()
}

/// Numbers of the Redis databases whose URLs are in a text of any kind, wherever their servers are.
pub fn redis_numbers(text: &str) -> BTreeSet<u32> {
    let is_redis = |before: &str| ["redis", "rediss", "valkey", "valkeys"].iter().any(|name| before.ends_with(name));
    let urls = text.match_indices("://").filter(|(at, _)| is_redis(&text[..*at])).filter_map(|(at, _)| {
        let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ',' | ';');
        text[at + 3..].split(ends).next()
    });
    let numbers = urls.filter_map(|url| {
        let (_, rest) = url.split_once("db=").or_else(|| url.split('?').next()?.rsplit_once('/'))?;
        rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    });
    numbers.collect()
}

/// Knows what has to change in the values of a set of variables.
struct Rewriter<'a> {
    changes: &'a Changes,
    services: Services<'a>,
    /// Variables to whose values others add a path or a number.
    bases: BTreeSet<String>,
}

impl<'a> Rewriter<'a> {
    fn new(variables: &'a Variables, bases: BTreeSet<String>, changes: &'a Changes) -> Self {
        Self { changes, services: Services::of(variables), bases }
    }

    /// The new name of a database if a variable holds the old one.
    fn new_name(&self, name: &str, value: &str) -> Option<String> {
        role_of(name).filter(|(_, role)| *role == Role::Database)?;
        let service = self.services.with(name).filter(|service| !service.is_elsewhere)?;
        if service.store() == Some(REDIS) {
            let number = value.parse().ok()?;
            return self.changes.redis.get(&(service.port.unwrap_or(6379), number)).map(u32::to_string);
        }
        // Without an address, it is the one that another variable leads to.
        let port = service.postgres_port();
        let is_meant = |(on, old): &(u16, String)| old == value && port.is_none_or(|port| port == *on);
        let is_postgres = service.store().is_none_or(|kind| kind == POSTGRES);
        let copied = self.changes.databases.iter().find(|(database, _)| is_postgres && is_meant(database));
        copied.map(|(_, new)| new).or_else(|| self.changes.other_databases.get(value)).cloned()
    }

    /// The new ports for the local addresses in a value that pass a test.
    fn new_ports(&self, value: &str, is_wanted: impl Fn(&Address) -> bool) -> Vec<(Range<usize>, String)> {
        let edit = |Address { port, digits, scheme, .. }: Address| {
            let new = *self.changes.ports.get(&port)?;
            Some(if digits.is_empty() {
                (digits, format!(":{new}"))
            } else if usual_port(scheme.as_deref()) == Some(new) {
                (digits.start - 1..digits.end, String::new())
            } else {
                (digits, new.to_string())
            })
        };
        addresses(value).into_iter().filter(is_wanted).filter_map(edit).collect()
    }

    /// Parts of a value and what takes their place, from the front to the back.
    fn edits(&self, name: &str, value: &str) -> Vec<(Range<usize>, String)> {
        let changes = self.changes;
        let is_own = |port: &u16| changes.servers.contains(port);
        // Beside the name of a container, it is the port there.
        let may_be_here = || self.services.with(name).is_none_or(|service| is_here(service.host));
        let configured = || {
            let port = value.parse().ok().filter(is_own)?;
            (name.to_ascii_uppercase().contains("PORT") && may_be_here()).then_some(port)
        };
        let port = own_port(name, value, &self.services).map(|(port, _)| port).or_else(configured);
        if let Some(new) = port.and_then(|port| changes.ports.get(&port)) {
            return vec![(0..value.len(), new.to_string())];
        }
        let of_own_servers = self.new_ports(value, |address| is_own(&address.port));
        if !of_own_servers.is_empty() {
            return of_own_servers;
        }
        if let Some(new) = self.new_name(name, value) {
            return vec![(0..value.len(), new)];
        }
        if let Some((server, number, at)) = redis_url(value) {
            // With a number behind it, an address is of no use for `${REDIS_URL}/1`.
            if self.bases.contains(name) && value[at.clone()].trim_matches('/').is_empty() {
                return Vec::new();
            }
            return changes.redis.get(&(server.port, number)).map(|new| (at, format!("/{new}"))).into_iter().collect();
        }
        let is_postgres = is_postgres_url(value);
        if let Some((database, at)) = database_url(value).filter(|(database, _)| is_local(&database.host)) {
            let other = changes.other_databases.get(&database.database);
            let copied = changes.databases.get(&(database.port, database.database)).filter(|_| is_postgres);
            if let Some(new) = copied.or(other) {
                return vec![(at, percent_encode(new))];
            }
        }
        if is_postgres { Vec::new() } else { self.new_ports(value, |address| is_web(address.scheme.as_deref())) }
    }
}

/// Applies the changes to variables that are not from a file.
pub fn rewritten(variables: &Variables, changes: &Changes) -> Variables {
    let rewriter = Rewriter::new(variables, BTreeSet::new(), changes);
    let new = |(name, value): (&String, &String)| {
        let mut out = value.clone();
        for (part, new) in rewriter.edits(name, value).into_iter().rev() {
            out.replace_range(part, &new);
        }
        (name.clone(), out)
    };
    variables.iter().map(new).collect()
}

/// Applies the changes to the text of a file.
pub fn rewrite(text: &str, changes: &Changes) -> String {
    let known = variables(text);
    let mut bases = BTreeSet::new();
    for _ in steps(&[text]) {
        let goes_on = |rest: &str| rest.starts_with(|c: char| c == '/' || c.is_ascii_digit());
        bases = referred(text, &known, |other, rest| goes_on(rest) || rest.is_empty() && bases.contains(other));
    }
    let rewriter = Rewriter::new(&known, bases, changes);
    let edited = |(name, expanded): (String, Expanded)| {
        let edits = rewriter.edits(&name, &expanded.value);
        (name, expanded, edits)
    };
    let values: Vec<_> = expanded(text, &known).into_iter().map(edited).collect();
    let changed = values.iter().filter(|(.., edits)| !edits.is_empty()).map(|(name, ..)| name.clone()).collect();
    let changed = with_dependents(text, &known, changed);
    let mut out = text.to_owned();
    for (_, expanded, edits) in values.iter().rev() {
        for (part, new) in edits.iter().rev() {
            // What such a variable contributes is replaced there, and this value follows.
            let touches = |from: &Range<usize>| from.start <= part.end && part.start <= from.end;
            if expanded.sources.iter().any(|(from, source)| touches(from) && changed.contains(source)) {
                continue;
            }
            // If it stays as it is, `${PROJECT}_dev` can still become `${PROJECT}_dev_1`.
            let same = expanded.value[part.clone()].chars().zip(new.chars()).take_while(|(old, new)| old == new);
            let same: usize = same.map(|(c, _)| c.len_utf8()).sum();
            let start = part.start + same;
            let Some(place) = expanded.place(&(start..part.end), text) else { continue };
            // Behind `$NAME`, the new text could become a part of that name, and behind a number a part of the number.
            let is_behind = start > 0 && expanded.places[start - 1].is_none();
            let is_open = !text[..place.start].ends_with('}');
            let is_number = expanded.value[..start].ends_with(|c: char| c.is_ascii_digit());
            let joins = |c: char| c.is_ascii_digit() && is_number || is_open && (c == '_' || c.is_ascii_alphanumeric());
            if !(is_behind && new[same..].starts_with(joins)) {
                out.replace_range(place, &new[same..]);
            }
        }
    }
    out
}

/// Addresses of the main checkout's servers in variables that have another value in the new checkout.
pub fn replaced_addresses(before: &Variables, after: &Variables, changes: &Changes) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (_, value) in before.iter().filter(|(name, value)| after.get(*name) != Some(value)) {
        // A name without a port would be found everywhere.
        let has_port = |address: &Address| !address.digits.is_empty() && changes.ports.contains_key(&address.port);
        let old = addresses(value).into_iter().filter(has_port);
        found.extend(old.map(|address| value[address.start..address.digits.end].to_owned()));
    }
    found
}

/// Gives a variable in a file for shells another value by a line behind its last assignment, if there is one. The
/// assignment itself stays as it is, because it can contain commands.
pub fn set_again(text: &str, name: &str, value: &str) -> String {
    let value = quoted(value);
    let last = assignments(text).into_iter().rfind(|assignment| assignment.name == name);
    let Some(last) = last.filter(|last| text[last.value.clone()] != *value.trim_matches(['"', '\''])) else {
        return text.to_owned();
    };
    let mut ends = text[last.value.end..].match_indices('\n').map(|(at, _)| last.value.end + at);
    // Behind a backslash, the same command goes on in the next line.
    let end = ends.find(|at| !text[..*at].ends_with('\\')).unwrap_or(text.len());
    format!("{}\nexport {name}={value}{}", &text[..end], &text[end..])
}

/// Takes back what [`set`] or [`set_again`] has done. `before` is the value from before, if there was one.
pub fn reset(text: &str, name: &str, before: Option<&str>) -> String {
    let without = unset(text, name);
    match before {
        Some(before) if variables(&without).get(name).is_none_or(|value| value != before) => set(text, name, before),
        _ => without,
    }
}

/// Takes the value away from a variable, and removes the line if there is nothing else in it.
fn unset(text: &str, name: &str) -> String {
    let mut text = set(text, name, "");
    if let Some(last) = assignments(&text).into_iter().rfind(|assignment| assignment.name == name) {
        let start = text[..last.value.start].rfind('\n').map_or(0, |at| at + 1);
        let end = text[last.value.end..].find('\n').map_or(text.len(), |at| last.value.end + at + 1);
        // Somebody may have added a command.
        if text[start..end].trim().trim_start_matches("export ") == format!("{name}=") {
            text.replace_range(start..end, "");
        }
    }
    text
}

/// A value as it has to be written so that dotenv, Compose and shells read the same.
fn quoted(value: &str) -> String {
    let is_plain = |c: char| c.is_alphanumeric() || "_-./:,@%+=".contains(c);
    if value.chars().all(is_plain) {
        value.to_owned()
    } else if !value.contains('\'') {
        format!("'{value}'")
    } else {
        // Not all of them understand the backslashes, but shells do. Without them, a value could be a command.
        let escaped = value.chars().flat_map(|c| "\"$\\`".contains(c).then_some('\\').into_iter().chain([c]));
        format!("\"{}\"", escaped.collect::<String>())
    }
}

/// Sets a variable: replaces the last assignment, or adds a line.
pub fn set(text: &str, name: &str, value: &str) -> String {
    let (mut out, value) = (text.to_owned(), quoted(value));
    match assignments(text).into_iter().rfind(|assignment| assignment.name == name) {
        Some(Assignment { value: old, .. }) => {
            let is_quoted = text[..old.start].ends_with(['"', '\'', '`']);
            let old = if is_quoted { old.start - 1..old.end + 1 } else { old };
            out.replace_range(old, &value);
        }
        None => {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("{name}={value}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes() -> Changes {
        Changes {
            ports: BTreeMap::from([(3000, 20010), (4000, 20011)]),
            databases: BTreeMap::from([((5432, "shop_dev".into()), "shop_dev_20010".into())]),
            ..Changes::default()
        }
    }

    /// The databases in a text that are of Postgres beyond doubt.
    fn postgres(text: &str) -> Vec<Postgres> {
        let found = databases(&variables(text)).into_values();
        found.filter_map(|(database, is_certain)| is_certain.then_some(database)).collect()
    }

    #[test]
    fn rewrite_changes_ports_of_own_servers() {
        assert_eq!(rewrite("PORT=3000\nAPI_PORT=4000\n", &changes()), "PORT=20010\nAPI_PORT=20011\n");
    }

    #[test]
    fn rewrite_changes_every_local_address_in_a_list() {
        let text = "ORIGINS=http://localhost:3000,http://127.0.0.1:4000,https://example.com:3000";
        let expected = "ORIGINS=http://localhost:20010,http://127.0.0.1:20011,https://example.com:3000";
        assert_eq!(rewrite(text, &changes()), expected);
    }

    #[test]
    fn an_android_emulator_has_other_addresses_for_this_machine() {
        let text = "PORT=3000\nA=http://10.0.2.2:3000\nB=ws://10.0.3.2:3000\nC_HOST=10.0.2.2\nC_PORT=4000\n";
        assert_eq!(rewrite(text, &changes()), text.replace("3000", "20010").replace("4000", "20011"));
    }

    #[test]
    fn rewrite_changes_the_name_of_a_local_database_only() {
        let text = "A=postgres://u:p@localhost:5432/shop_dev?schema=public\nB=postgres://db.example.com/shop_dev";
        let expected =
            "A=postgres://u:p@localhost:5432/shop_dev_20010?schema=public\nB=postgres://db.example.com/shop_dev";
        assert_eq!(rewrite(text, &changes()), expected);
    }

    #[test]
    fn rewrite_changes_a_database_name_in_its_own_variable() {
        assert_eq!(
            rewrite("DB_NAME=shop_dev\nTITLE=shop_dev\n", &changes()),
            "DB_NAME=shop_dev_20010\nTITLE=shop_dev\n"
        );
    }

    #[test]
    fn rewrite_keeps_comments_quotes_spacing_and_line_ends() {
        let text =
            "# http://localhost:3000\r\n  export URL = \"http://localhost:3000/a#b\" # main\r\nX='a\nPORT=3000\nb'\r\n";
        let expected = "# http://localhost:3000\r\n  export URL = \"http://localhost:20010/a#b\" # main\r\nX='a\nPORT=3000\nb'\r\n";
        assert_eq!(rewrite(text, &changes()), expected);
    }

    /// The names and values in the text of an environment file.
    fn read(text: &str) -> Vec<(String, &str)> {
        assignments(text).into_iter().map(|a| (a.name, &text[a.value])).collect()
    }

    #[test]
    fn a_comment_can_follow_after_any_white_space() {
        let found = read("PORT=3000\t# web\nCOLOR=#fff\nEMPTY= # nothing\nURL=http://a/#b # c\nQUOTED='a #b'\t#c\n");
        let expected = [("PORT", "3000"), ("COLOR", "#fff"), ("EMPTY", ""), ("URL", "http://a/#b"), ("QUOTED", "a #b")];
        assert_eq!(found, expected.map(|(name, value)| (name.to_owned(), value)));
    }

    #[test]
    fn a_mark_in_front_of_the_text_is_not_part_of_a_name() {
        assert_eq!(rewrite("\u{feff}PORT=3000\r\n", &changes()), "\u{feff}PORT=20010\r\n");
    }

    #[test]
    fn a_line_for_shells_can_have_several_assignments() {
        let found = read("export A=1 B='x y';export C=\"3\" && export D=4;export E=5; echo # F=6\nG=a b;c H=1\n");
        let expected = [("A", "1"), ("B", "x y"), ("C", "3"), ("D", "4"), ("E", "5"), ("G", "a b;c H=1")];
        assert_eq!(found, expected.map(|(name, value)| (name.to_owned(), value)));
        let found = read("A=1; export A\nB=2 C=3; export B C\nexport D=Host=a;Port=4\nE=5; export F\n");
        let expected = [("A", "1"), ("B", "2"), ("C", "3"), ("D", "Host=a;Port=4"), ("E", "5; export F")];
        assert_eq!(found, expected.map(|(name, value)| (name.to_owned(), value)));
    }

    /// The address of this machine in the local network, if it is in one.
    fn own_address() -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
        // This sends nothing.
        socket.connect("192.0.2.1:9").ok()?;
        Some(socket.local_addr().unwrap().ip())
    }

    #[test]
    fn an_address_in_the_local_network_counts_if_it_is_the_one_of_this_machine() {
        let text = |host: &str| {
            format!("A=http://{host}:3000\nB=postgres://{host}/shop_dev\nEXPO_API_HOST={host}\nEXPO_API_PORT=4000\n")
        };
        // This one is only for examples.
        assert_eq!(rewrite(&text("192.0.2.1"), &changes()), text("192.0.2.1"));
        if let Some(own) = own_address() {
            let new = text(&own.to_string()).replace(":3000", ":20010").replace("shop_dev", "shop_dev_20010");
            assert_eq!(rewrite(&text(&own.to_string()), &changes()), new.replace("4000", "20011"));
        }
    }

    #[test]
    fn only_the_variable_with_the_name_of_a_database_changes() {
        let names = ["TYPE", "USER", "PASSWORD", "SCHEMA"].map(|word| format!("DB_{word}=shop_dev\n")).concat();
        let text = |name: &str| format!("DB_HOST=localhost\nDB_NAME={name}\n{names}");
        assert_eq!(rewrite(&text("shop_dev"), &changes()), text("shop_dev_20010"));
    }

    #[test]
    fn a_database_of_the_same_name_on_another_server_stays() {
        for text in [
            "PROD_DB_HOST=db.example.net\nPROD_DB_NAME=shop_dev\n",
            "DB_HOST=localhost:5433\nDB_NAME=shop_dev\n",
            "MYSQL_DATABASE=shop_dev\n",
            "POSTGRES_DB=shop_dev\nDATABASE_URL=postgres://me@db:5432/shop_dev\n",
        ] {
            assert_eq!(rewrite(text, &changes()), text);
        }
        // Programs that read this variable look for it on this machine.
        let text = "PGDATABASE=shop_dev\nPROD=postgres://me@db:5432/shop_dev\n";
        assert_eq!(rewrite(text, &changes()), text.replacen("shop_dev", "shop_dev_20010", 1));
    }

    #[test]
    fn a_name_beside_the_address_of_another_machine_stays() {
        for (address, name) in [
            ("X_HOST=db.example.net", "X_DATABASE"),
            ("X_ACCOUNT=ab12345.eu-central-1", "X_DATABASE"),
            ("X_ENDPOINT=https://abc.documents.example.net:443/", "X_DATABASE"),
            ("X_URI=neo4j+s://abc.example.net", "X_DATABASE"),
            // For a server of the project, this would be this machine.
            ("DB_HOST=nas.local", "DB_NAME"),
        ] {
            let text = format!("DATABASE_URL=postgres://localhost/shop_dev\n{address}\n{name}=shop_dev\n");
            assert_eq!(rewrite(&text, &changes()), text.replacen("shop_dev", "shop_dev_20010", 1), "{address}");
        }
        // With a port of its own, a database is not the one of the same name elsewhere.
        let port = "DB_PORT=5432\nDB_NAME=shop_dev\nLIVE_URL=postgres://db.example.net/shop_dev\n";
        // A web address is that of the project itself.
        let page = "X_URL=https://shop.example.net\nX_DATABASE=shop_dev\n";
        for text in ["X_URL=http://localhost:8000\nX_DATABASE=shop_dev\n", page, port] {
            assert_eq!(rewrite(text, &changes()), text.replacen("shop_dev", "shop_dev_20010", 1));
        }
        // The address of a similar one does not count then.
        for address in ["X_DB_URL=https://reports.example.net", "X_DB_ENDPOINT=x.rds.example.net"] {
            let text = format!("DB_HOST=localhost\nDB_NAME=shop_dev\n{address}\nX_DB_NAME=shop_dev\n");
            assert_eq!(rewrite(&text, &changes()), text.replacen("shop_dev", "shop_dev_20010", 1), "{address}");
        }
    }

    #[test]
    fn the_name_of_a_database_changes_beside_the_port_of_the_server_that_uses_it() {
        let text = "ORDERS_PORT=3000\nORDERS_DB=shop_dev\nAUTH_HOST=0.0.0.0\nAUTH_DATABASE=shop_dev\n";
        assert_eq!(rewrite(text, &changes()), text.replace("3000", "20010").replace("shop_dev", "shop_dev_20010"));
    }

    #[test]
    fn a_name_is_encoded_only_in_a_url() {
        let changes = Changes { databases: [((5432, "a b".into()), "a b_1".into())].into(), ..Changes::default() };
        let text = "PGDATABASE='a b'\nURL=postgres://localhost/a%20b?x=1\n";
        assert_eq!(rewrite(text, &changes), "PGDATABASE='a b_1'\nURL=postgres://localhost/a%20b_1?x=1\n");
    }

    #[test]
    fn references_to_other_variables_are_resolved() {
        let text = "A=1\nB=${A}2$A\nC=${B}3\nD=${X:-4}\nE=${A-5}\nF=a\\$A\nG=$X${Y}\nH=$H:6\n";
        let expected = ["1", "121", "1213", "4", "1", "a$A", "$X${Y}", "$H:6"];
        assert_eq!(variables(text).into_values().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn variables_that_refer_to_each_other_do_not_fill_the_memory() {
        let many = |name: &str| format!("${{{name}}}").repeat(1000);
        let found = variables(&format!("A={}\nB={}\nC={}\n", many("B"), many("C"), many("A")));
        assert!(found.values().all(|value| value.len() < 10_000));
    }

    #[test]
    fn a_reference_stays_where_it_is() {
        let text = "PORT=3000\nUSER=me\nURL=\"http://${USER}@localhost:$PORT/\"\n\
                    DB=\"postgres://${USER}:${PASSWORD-x}@localhost/shop_dev\"\n";
        assert_eq!(postgres(text)[0].password.as_deref(), Some("x"));
        assert_eq!(rewrite(text, &changes()), text.replace("3000", "20010").replace("shop_dev", "shop_dev_20010"));
        let text = "APP=http://localhost:3000\nP=shop\nDB=postgres://localhost/${P}_dev?from=${APP}\n";
        let new = rewrite(text, &changes());
        assert_eq!(new, text.replace("3000", "20010").replace("_dev", "_dev_20010"));
        assert_eq!(rewrite(&new, &changes().reversed()), text);
    }

    #[test]
    fn nothing_becomes_a_part_of_the_name_or_the_number_in_front_of_it() {
        let redis = Changes { redis: [((6379, 1), 12)].into(), ..changes() };
        for text in [
            "A=shop_dev\nURL=postgres://localhost/$A\n",
            "A=shop_dev\nURL=\"postgres://localhost/$A?schema=public\"\n",
            "A=dev\nURL=postgres://localhost/shop_$A\n",
            "N=1\nURL=redis://localhost/$N\n",
            "N=1\nURL=redis://localhost/${N}\n",
        ] {
            assert_eq!(rewrite(text, &redis), text);
        }
        let text = "A=dev\nURL=postgres://localhost/shop_${A}\n";
        assert_eq!(rewrite(text, &redis), text.replace("}", "}_20010"));
    }

    #[test]
    fn what_another_variable_contributes_changes_only_there() {
        let changes = Changes { redis: [((6379, 0), 3)].into(), ..changes() };
        let text = "R=redis://localhost:6379\nBROKER=${R}\nCACHE=\"$R\"\nD=postgres://localhost/shop_dev\nTEST=${D}\n";
        let new = text.replace("6379", "6379/3").replace("shop_dev", "shop_dev_20010");
        assert_eq!(rewrite(text, &changes), new);
        assert_eq!(rewrite(&new, &changes.reversed()), text.replace("6379", "6379/0"));
        let chain = "DB_NAME=shop_dev\nA=${DB_NAME}\nB=${A}\nURL=postgres://localhost/${B}\n";
        assert_eq!(rewrite(chain, &changes), chain.replace("shop_dev", "shop_dev_20010"));
    }

    #[test]
    fn an_address_to_which_others_add_a_number_gets_none_itself() {
        let changes = Changes { redis: [((6379, 0), 3), ((6379, 1), 4)].into(), ..Changes::default() };
        assert_eq!(
            rewrite("R=redis://localhost:6379\nA=${R}?a=1\n", &changes),
            "R=redis://localhost:6379/3\nA=${R}?a=1\n"
        );
        for text in [
            "R=redis://localhost:6379\nQUEUE=${R}/1\n",
            "R=redis://localhost:6379/\nQUEUE=${R}1\n",
            "R=redis://localhost:6379\nA=${R}\nQUEUE=${A}/1\n",
        ] {
            let new = rewrite(text, &changes);
            assert_eq!(new, text.replace("}/1", "}/4").replace("}1", "}4"));
            assert_eq!(rewrite(&new, &changes.reversed()), text);
        }
    }

    #[test]
    fn a_default_is_replaced_where_it_is() {
        let text = "export PORT=${PORT:-3000}\nexport DB=\"${DB:-postgres://localhost/shop_dev}\"\n\
                    URL=http://localhost:${API-4000}/a\n";
        assert_eq!(postgres(text).len(), 1);
        let expected = text.replace("3000", "20010").replace("4000", "20011").replace("shop_dev", "shop_dev_20010");
        assert_eq!(rewrite(text, &changes()), expected);
        let redis = Changes { redis: [((6379, 0), 3)].into(), ..Changes::default() };
        for (text, expected) in [
            ("R=${R:-redis://localhost:6379}", "R=${R:-redis://localhost:6379/3}"),
            ("P=6379\nR=redis://localhost:$P", "P=6379\nR=redis://localhost:$P/3"),
        ] {
            assert_eq!(rewrite(text, &redis), expected);
        }
    }

    #[test]
    fn the_user_is_known_but_no_other_variable_of_our_own() {
        let user = std::env::var("USER").unwrap_or("$USER".into());
        assert_eq!(
            variables("A=postgres://$USER@localhost/a\nB=$CARGO_PKG_NAME\n")["A"],
            format!("postgres://{user}@localhost/a")
        );
        let text = "A=postgres://$DB_USER@localhost/shop_dev\n";
        assert_eq!((postgres(text), rewrite(text, &changes())), (vec![], text.to_owned()));
        assert_eq!(postgres("A=postgres://me:pa$word@localhost/a\n")[0].password.as_deref(), Some("pa$word"));
    }

    #[test]
    fn a_name_is_replaced_in_the_variable_that_a_url_refers_to() {
        let text = "DB_HOST=localhost\nDB_PORT=5432\nDB_NAME=shop_dev\nURL=postgres://me@$DB_HOST:$DB_PORT/$DB_NAME\n";
        assert_eq!(postgres(text).len(), 2);
        let new = rewrite(text, &changes());
        assert_eq!(new, text.replace("shop_dev", "shop_dev_20010"));
        assert_eq!(variables(&new)["URL"], "postgres://me@localhost:5432/shop_dev_20010");
    }

    #[test]
    fn an_address_that_depends_on_unknown_variables_stays() {
        let text = "URL=postgres://me:${PASSWORD}@localhost/shop_dev\nREDIS_URL=redis://:${PASSWORD}@localhost:6379\n";
        assert_eq!((postgres(text), redis_databases(&variables(text))), (vec![], vec![]));
        assert_eq!(rewrite(text, &changes()), text);
    }

    #[test]
    fn rewrite_does_not_touch_shared_services() {
        let text = "REDIS_URL=redis://localhost:3000\nDB_PORT=3000\nSMTP_PORT=4000\n";
        assert_eq!(rewrite(text, &changes()), text);
    }

    #[test]
    fn rewrite_does_not_touch_numbers_that_only_start_like_a_port() {
        let text = "A=http://localhost:30001\nB=http://localhost:300\nTIMEOUT=3000\n";
        assert_eq!(rewrite(text, &changes()), text);
    }

    #[test]
    fn rewrite_survives_text_that_is_not_ascii() {
        assert_eq!(rewrite("GREETING=grüß→localhost:3000\n", &changes()), "GREETING=grüß→localhost:20010\n");
        assert_eq!(rewrite("A=„http://localhost:3000“\n", &changes()), "A=„http://localhost:20010“\n");
    }

    #[test]
    fn databases_reads_urls_with_a_driver_and_encoded_passwords() {
        let found = postgres("U=postgresql+asyncpg://me:p%40ss@127.0.0.1:5433/app\n");
        let expected = Postgres {
            host: "127.0.0.1".into(),
            port: 5433,
            user: "me".into(),
            password: Some("p@ss".into()),
            database: "app".into(),
        };
        assert_eq!(found, [expected]);
    }

    #[test]
    fn databases_reads_separate_variables() {
        let found = postgres(
            "DB_CONNECTION=pgsql\nDB_HOST=127.0.0.1\nDB_PORT=5432\nDB_DATABASE=app\nDB_USERNAME=me\nDB_PASSWORD=x\n",
        );
        assert_eq!(found[0].database, "app");
        assert_eq!(found[0].password.as_deref(), Some("x"));
    }

    #[test]
    fn databases_ignores_other_servers_and_kinds() {
        assert_eq!(postgres("A=postgres://db/app\nB=mysql://localhost/app\nDB_NAME=app\nDB_PORT=3306\n"), []);
    }

    #[test]
    fn databases_reads_the_parameters_of_a_url() {
        let found = postgres("U=postgresql:///app?host=/tmp&user=me&port=5433\n");
        assert_eq!((found[0].host.as_str(), found[0].user.as_str(), found[0].port), ("/tmp", "me", 5433));
    }

    #[test]
    fn databases_reads_a_login_beside_the_url() {
        let found = postgres("X_URL=jdbc:postgresql://localhost/app\nX_USERNAME=me\nX_PASSWORD=pw\n");
        assert_eq!((found[0].user.as_str(), found[0].password.as_deref()), ("me", Some("pw")));
    }

    #[test]
    fn a_database_of_unknown_kind_is_not_certain() {
        let is_certain = |text: &str| {
            databases(&variables(text)).into_values().map(|(_, is_certain)| is_certain).collect::<Vec<_>>()
        };
        for address in ["DB_HOST=localhost", "DB_PORT=32768", "TYPEORM_USERNAME=me\nTYPEORM_HOST=localhost:5433"] {
            assert_eq!(is_certain(&format!("{address}\nDB_NAME=app\nTYPEORM_DATABASE=app\n")), [false], "{address}");
        }
        assert_eq!(is_certain("DB_HOST=localhost\nDB_USER=postgres\nDB_NAME=app\n"), [true]);
        // Nobody says where the server is, but there is a usual place.
        assert_eq!(is_certain("PGDATABASE=app\nPGPASSWORD=pw\n"), [false]);
        assert_eq!(is_certain("PGHOST=localhost\nPGDATABASE=app\n"), [true]);
    }

    #[test]
    fn settings_of_an_image_for_containers_are_not_an_address() {
        assert_eq!(postgres("POSTGRES_USER=me\nPOSTGRES_PASSWORD=pw\nPOSTGRES_DB=app\n"), []);
    }

    #[test]
    fn ports_tells_own_ports_from_mentioned_ones() {
        let mut ports = Ports::default();
        ports.add(&variables(
            "PORT=3000\nWEB_PORT=5173\nBACKEND=http://localhost:8000/x\nREDIS=redis://localhost:6379\nPGPORT=5432\n",
        ));
        let expected = Ports {
            main: BTreeSet::from([3000]),
            own: BTreeMap::from([(3000, "PORT".into()), (5173, "WEB_PORT".into())]),
            of_data: BTreeSet::from([5432, 6379]),
            mentioned: BTreeMap::from([(8000, "BACKEND".into())]),
            here: BTreeSet::from([6379, 8000]),
            hosts: BTreeSet::from(["localhost".into()]),
            published: BTreeMap::from([(5173, "WEB_PORT".into()), (5432, "PGPORT".into())]),
        };
        assert_eq!(ports, expected);
    }

    #[test]
    fn ports_of_other_servers_are_not_our_own() {
        let own = |text: &str| {
            let mut ports = Ports::default();
            ports.add(&variables(text));
            ports.own.len()
        };
        for other in [
            "API_HOST=api.example.net\nAPI_PORT=8443\n",
            "TYPEORM_PORT=32768\nTYPEORM_USERNAME=me\nTYPEORM_DATABASE=app\n",
            "ORM_HOST=localhost\nORM_PORT=32768\nORM_USER=me\nORM_PASSWORD=pw\nORM_DB_NAME=app\n",
            "RTC_MIN_PORT=40000\nRTC_MAX_PORT=49999\n",
            "MQTT_PORT=1884\n",
            "PORT=5432\n",
        ] {
            assert_eq!(own(other), 0, "{other}");
        }
        for ours in [
            "PORT=8025\n",
            "WEB_PORT=8108\nCONSUL_PORT=8500\n",
            "EMAIL_SERVICE_PORT=4003\n",
            "API_HOST=0.0.0.0\nAPI_PORT=4000\n",
            "APP_HOST=shop.test\nAPP_PORT=4000\n",
            "DB=app\nPORT=4000\n",
            "ORDERS_PORT=4000\nORDERS_DB=orders\n",
        ] {
            assert_eq!(own(ours), 1, "{ours}");
        }
    }

    #[test]
    fn set_again_adds_a_line_and_changes_no_other() {
        let set = |text| set_again(text, "A", "new");
        assert_eq!(set("export A=1 \\\n  B=2\nC=$A\n"), "export A=1 \\\n  B=2\nexport A=new\nC=$A\n");
        assert_eq!(set("A=$(date \"+%s\") # why"), "A=$(date \"+%s\") # why\nexport A=new");
        for unchanged in ["export A=1\nexport A=new\n", "B=1\n"] {
            assert_eq!(set(unchanged), unchanged);
        }
        // Otherwise, it would be a command.
        let once = set_again("A=1\n", "A", "/o'neil/$(date)");
        assert_eq!(once, "A=1\nexport A=\"/o'neil/\\$(date)\"\n");
        assert_eq!(set_again(&once, "A", "/o'neil/$(date)"), once);
    }

    #[test]
    fn reset_leaves_what_somebody_has_added_to_the_line() {
        assert_eq!(reset("A=1\nexport B=\"x\ny\"\r\nC=3", "B", None), "A=1\nC=3");
        assert_eq!(reset("A=1\nB=2", "B", None), "A=1\n");
        assert_eq!(reset("export A=1\nexport A='2 3'\n", "A", Some("1")), "export A=1\n");
        for (before, value) in [(None, ""), (Some("1"), "1")] {
            assert_eq!(reset("export A=2; date\n", "A", before), format!("export A={value}; date\n"));
        }
    }

    #[test]
    fn set_replaces_or_adds_a_variable() {
        assert_eq!(set("A=1\nB=2", "A", "3"), "A=3\nB=2");
        assert_eq!(set("A=1", "C", "4"), "A=1\nC=4\n");
    }

    #[test]
    fn set_writes_quotes_only_where_shells_need_them() {
        assert_eq!(set("", "A", "/my files/a.yaml:b.yaml"), "A='/my files/a.yaml:b.yaml'\n");
        assert_eq!(set("", "A", "/o'neil/my files"), "A=\"/o'neil/my files\"\n");
        assert_eq!(set("A='/my files' # a\n", "A", "/grüße/files"), "A=/grüße/files # a\n");
        assert_eq!(set("A=\"x\"\n", "A", "a;b"), "A='a;b'\n");
    }

    #[test]
    fn the_address_of_a_website_need_not_say_its_port() {
        let ports = BTreeMap::from([(80, 20010), (443, 20011)]);
        let changes = Changes { ports, ..Changes::default() };
        let old = "A=http://localhost\nB=\"https://localhost/x,http://shop.localhost/y\"\nC=http://x.test,localhost\n";
        let new = "A=http://localhost:20010\nB=\"https://localhost:20011/x,http://shop.localhost:20010/y\"\n\
                   C=http://x.test,localhost\n";
        assert_eq!((rewrite(old, &changes), rewrite(new, &changes.reversed())), (new.into(), old.into()));
        // Without a port, there is nothing to look for in other files.
        assert_eq!(replaced_addresses(&variables(old), &variables(new), &changes), BTreeSet::new());
        assert_eq!(web_ports(old), BTreeSet::new());
    }

    #[test]
    fn is_env_file_leaves_out_samples() {
        let names = [".env", ".env.local", ".env.example", ".dev.vars", "prod.env", "environment.ts"];
        assert_eq!(names.map(is_env_file), [true, true, false, true, true, false]);
    }

    #[test]
    fn redis_databases_get_the_number_of_the_checkout() {
        let changes = Changes { redis: [((6379, 0), 3), ((6379, 1), 4)].into(), ..Changes::default() };
        let rewritten = |value: &str| rewrite(&format!("A={value}"), &changes)[2..].to_owned();
        assert_eq!(rewritten("redis://localhost:6379"), "redis://localhost:6379/3");
        assert_eq!(rewritten("redis://:pw@127.0.0.1/1"), "redis://:pw@127.0.0.1/4");
        assert_eq!(rewritten("redis://localhost:6379/0?timeout=5"), "redis://localhost:6379/3?timeout=5");
        for other in ["redis://localhost:6380/0", "redis://cache.example.net:6379/0"] {
            assert_eq!(rewritten(other), other);
        }
    }

    #[test]
    fn the_number_of_a_redis_database_can_have_a_variable_of_its_own() {
        let changes = Changes { redis: [((6380, 1), 4)].into(), ..Changes::default() };
        let text =
            "REDIS_HOST=localhost\nREDIS_PORT=6380\nREDIS_DB=1\nX_DB=1\nR=redis://$REDIS_HOST:$REDIS_PORT/$REDIS_DB\n";
        assert_eq!(rewrite(text, &changes), text.replace("REDIS_DB=1", "REDIS_DB=4"));
    }

    #[test]
    fn redis_databases_are_found_with_their_password() {
        let text = "A=redis://user:p%40ss@localhost:6380/2\nB=redis://redis:6379\n";
        let found = redis_databases(&variables(text));
        let server =
            redis::Server { host: "localhost".into(), port: 6380, user: "user".into(), password: Some("p@ss".into()) };
        assert_eq!(found, [(server, 2)]);
    }

    #[test]
    fn numbers_of_redis_databases_are_found_in_any_text() {
        let text = "CACHES = {'LOCATION': 'redis://127.0.0.1:6379/1'}\nbroker: redis://a:6379/2,redis://b:6379/3\n\
                    url = \"rediss://:pw@${HOST}:6379?db=4\" # http://localhost/5\nplain: redis://localhost:6379\n";
        assert_eq!(redis_numbers(text), BTreeSet::from([1, 2, 3, 4]));
    }

    /// Replaces something of every kind.
    fn all_changes() -> Changes {
        Changes {
            redis: BTreeMap::from([((6379, 0), 3), ((6379, 1), 4)]),
            servers: BTreeSet::from([5433]),
            ports: BTreeMap::from([(3000, 20_010), (3001, 20_011), (5433, 20_012)]),
            databases: BTreeMap::from([((5432, "shop".to_owned()), "shop_20010".to_owned())]),
            other_databases: BTreeMap::from([("stock".to_owned(), "stock_20010".to_owned())]),
        }
    }

    #[test]
    fn reversed_changes_lead_back_to_the_original() {
        let original = "PORT=3000\nAPI_URL='http://localhost:3001/v1' # local\nREDIS_URL=redis://localhost:6379\n\
                        QUEUE=redis://localhost:6379/1\nDATABASE_URL=postgres://u:p@localhost:5432/shop?x=1\n\
                        OWN=postgres://localhost:5433/own\nSTOCK=mysql://localhost:3306/stock\nDB_NAME=stock\n";
        let changed = rewrite(original, &all_changes());
        let back = rewrite(&changed, &all_changes().reversed());
        assert_ne!(changed, original);
        // The number of the first Redis database is optional.
        assert_eq!(back.replace("6379/0", "6379"), original);
    }

    #[test]
    fn changes_can_be_saved() {
        let text = serde_json::to_string(&all_changes()).unwrap();
        assert_eq!(serde_json::from_str::<Changes>(&text).unwrap(), all_changes());
    }
}
