//! Gives checkouts numbered databases of their own on a Redis server.
//!
//! A Redis server has 16 databases by default, and programs choose one by its number in the URL. Queues,
//! caches and sessions are keys in it. With a number of its own, a checkout neither takes the jobs of
//! another one nor reads its cache. Messages (`PUBLISH`) still reach everybody.

use super::{MARK, Owner, PATIENCE, connect, place};
use crate::fsx;
use crate::path::file_name;
use crate::state::random;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;

/// In every database that belongs to a checkout, this key holds the mark of its owner.
const KEY: &str = "agentree:owner";
/// Empties the current database if it has a certain mark. In one step, because somebody else may just be getting it.
const EMPTY: &str = "if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end \
                     redis.call('FLUSHDB') \
                     return 1";

/// A Redis server on this machine.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
}

/// A database that belongs to a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub host: String,
    pub port: u16,
    /// The number in the main checkout.
    pub source: u32,
    pub number: u32,
    /// What our key in it holds.
    pub mark: String,
}

enum Reply {
    Text(String),
    Nothing,
    List(Vec<Reply>),
}

struct Client {
    stream: BufReader<TcpStream>,
}

impl Client {
    fn connect(server: &Server) -> Result<Self> {
        let stream = connect(&server.host, server.port)?;
        stream.set_read_timeout(Some(PATIENCE))?;
        let mut client = Self { stream: BufReader::new(stream) };
        match (&server.password, server.user.as_str()) {
            (Some(password), "") => drop(client.ask(&["AUTH", password])?),
            (Some(password), user) => drop(client.ask(&["AUTH", user, password])?),
            (None, _) => {}
        }
        Ok(client)
    }

    fn ask(&mut self, words: &[&str]) -> Result<Reply> {
        let mut message = format!("*{}\r\n", words.len()).into_bytes();
        for word in words {
            message.extend_from_slice(format!("${}\r\n{word}\r\n", word.len()).as_bytes());
        }
        self.stream.get_mut().write_all(&message)?;
        self.receive(0)
    }

    fn receive(&mut self, depth: u32) -> Result<Reply> {
        let mut line = String::new();
        self.stream.read_line(&mut line)?;
        let line = line.trim_end();
        let (kind, rest) = line.split_at_checked(1).context("Redis closed the connection")?;
        let length = || rest.parse::<i64>().context("this does not look like a Redis server");
        Ok(match kind {
            "+" | ":" => Reply::Text(rest.to_owned()),
            "-" => bail!("{rest}"),
            "$" => match usize::try_from(length()?) {
                Ok(length) => {
                    ensure!(length < 1 << 20, "this does not look like a Redis server");
                    let mut text = vec![0; length + 2];
                    self.stream.read_exact(&mut text)?;
                    text.truncate(length);
                    Reply::Text(String::from_utf8_lossy(&text).into_owned())
                }
                Err(_) => Reply::Nothing,
            },
            "*" if depth < 4 => {
                let items = (0..length()?.clamp(0, 1024)).map(|_| self.receive(depth + 1));
                Reply::List(items.collect::<Result<_>>()?)
            }
            _ => bail!("this does not look like a Redis server"),
        })
    }

    fn text(&mut self, words: &[&str]) -> Result<Option<String>> {
        Ok(match self.ask(words)? {
            Reply::Text(text) => Some(text),
            Reply::List(items) => items.into_iter().rev().find_map(|item| match item {
                Reply::Text(text) => Some(text),
                _ => None,
            }),
            Reply::Nothing => None,
        })
    }

    /// Makes sure that the server is on this machine before we change anything there.
    fn ensure_here(&mut self, server: &Server, trusted_ports: &[u16]) -> Result<()> {
        // Not every server knows these questions, and not every user may ask them.
        if trusted_ports.contains(&server.port) {
            return Ok(());
        }
        // Servers before version 5 do not say which of their clients we are.
        let name = format!("agentree-{:016x}", random());
        self.ask(&["CLIENT", "SETNAME", &name])?;
        let (clients, about) = (self.text(&["CLIENT", "LIST"])?, self.text(&["INFO", "server"])?);
        let (clients, about) = (clients.unwrap_or_default(), about.unwrap_or_default());
        let own = format!(" name={name} ");
        let we = clients.lines().find(|line| line.contains(&own)).unwrap_or_default();
        let address = we.split(' ').find_map(|field| field.strip_prefix("addr=")).unwrap_or_default();
        let run = about.lines().find_map(|line| line.strip_prefix("run_id:")).unwrap_or_default();
        let (Ok(address), false) = (address.parse(), run.is_empty()) else {
            bail!("this is not a Redis server that agentree knows")
        };
        let (own_end, client) = (self.stream.get_ref().local_addr().ok(), place::Client::At(address));
        let seen = place::Seen { host: &server.host, port: server.port, own_end, client, run: run.to_owned() };
        place::find(&seen, &[]).map(drop)
    }

    /// Goes to a database and returns its mark, if it has one.
    fn enter(&mut self, number: u32) -> Result<Option<String>> {
        self.ask(&["SELECT", &number.to_string()])?;
        self.text(&["GET", KEY])
    }

    /// How many keys the current database has.
    fn size(&mut self) -> Result<u64> {
        let size = self.text(&["DBSIZE"])?.and_then(|text| text.parse().ok());
        size.context("this does not look like a Redis server")
    }

    /// Marks the current database, unless it has a mark already. Returns whether it has this one then.
    fn mark(&mut self, mark: &str) -> Result<bool> {
        self.ask(&["SET", KEY, mark, "NX"])?;
        Ok(self.text(&["GET", KEY])?.as_deref() == Some(mark))
    }

    /// Empties the current database if it has a certain mark. Returns whether it had that.
    fn empty(&mut self, mark: &str) -> Result<bool> {
        match self.text(&["EVAL", EMPTY, "1", KEY, mark]) {
            // Dragonfly refuses to do that in a script. If there was no answer, the next one would be to this question.
            Err(error) if !error.is::<std::io::Error>() => {
                let has_it = self.replace_mark(mark, mark)?;
                if has_it {
                    self.ask(&["FLUSHDB"])?;
                }
                Ok(has_it)
            }
            result => Ok(result?.as_deref() == Some("1")),
        }
    }

    /// Replaces the mark of the current database if it is still `old`. Of several who do that, only one succeeds.
    fn replace_mark(&mut self, old: &str, new: &str) -> Result<bool> {
        self.ask(&["WATCH", KEY])?;
        if self.text(&["GET", KEY])?.as_deref() != Some(old) {
            self.ask(&["UNWATCH"])?;
            return Ok(false);
        }
        self.ask(&["MULTI"])?;
        self.ask(&["SET", KEY, new])?;
        // Without an answer, somebody else was faster.
        Ok(self.text(&["EXEC"])?.is_some())
    }

    /// Who has which of the databases: `taken` tells it for some of them, and the marks for others.
    fn users(&mut self, count: u32, taken: &BTreeMap<u32, String>) -> Result<String> {
        let mut users = BTreeMap::<String, Vec<String>>::new();
        for number in (1..count).rev() {
            let mark = self.enter(number)?;
            let by_mark = || mark.as_deref().and_then(parts).map(|(file, _)| file_name(&file.with_extension("")));
            let user = taken.get(&number).cloned().or_else(by_mark);
            let user = user.unwrap_or_else(|| "programs that agentree does not know".into());
            users.entry(user).or_default().push(number.to_string());
        }
        let list = users.iter().map(|(user, numbers)| format!("{} by {user}", numbers.join(", ")));
        Ok(list.collect::<Vec<_>>().join("; "))
    }
}

/// The file of the checkout that a mark names, and the key of its repository. See [`Owner::mark`].
fn parts(mark: &str) -> Option<(&Path, &str)> {
    let (file, rest) = mark.strip_prefix(MARK)?.rsplit_once(" [")?;
    Some((Path::new(file), rest.split_once(' ')?.0))
}

/// Whether a mark is that of a checkout of this repository which is gone, or which was interrupted before it could
/// write down that it has the database.
fn is_abandoned(mark: &str, key: &str) -> bool {
    parts(mark).is_some_and(|(file, known)| known == key && !key.is_empty() && fsx::is_gone(file))
}

/// Finds an empty database for a checkout that has number `source` in the main checkout. Those in `taken` belong to
/// others, even if they are empty. If there is no other, the error says who has them.
pub fn claim(server: &Server, source: u32, owner: Owner, taken: &BTreeMap<u32, String>) -> Result<Share> {
    let mark = owner.mark();
    let mut client = Client::connect(server)?;
    client.ensure_here(server, owner.trusted_ports)?;
    let count =
        client.text(&["CONFIG", "GET", "databases"]).ok().flatten().and_then(|text| text.parse().ok()).unwrap_or(16);
    // Projects choose low numbers.
    for number in (1..count).rev().filter(|number| !taken.contains_key(number)) {
        let is_ours = match client.enter(number)? {
            None => client.size()? == 0 && client.mark(&mark)?,
            // With anything else in it, somebody may still need it.
            Some(other) => {
                is_abandoned(&other, owner.key) && client.size()? == 1 && client.replace_mark(&other, &mark)?
            }
        };
        if is_ours {
            return Ok(Share { host: server.host.clone(), port: server.port, source, number, mark });
        }
    }
    bail!(
        "all are taken: {}. To empty one that nobody needs: redis-cli -p {} -n <number> FLUSHDB. To get more of them: \
         redis-server --databases 64",
        client.users(count, taken)?,
        server.port
    )
}

/// Whether a database still belongs to its checkout. Restores the mark if it got lost, for example because tests have
/// emptied the database.
pub fn confirm(server: &Server, share: &Share, trusted_ports: &[u16]) -> Result<bool> {
    let mut client = Client::connect(server)?;
    client.ensure_here(server, trusted_ports)?;
    client.enter(share.number)?;
    client.mark(&share.mark)
}

/// Empties a database of a checkout. It does not matter if that has happened already. Fails if there is something in it
/// but not our mark.
pub fn release(server: &Server, share: &Share, trusted_ports: &[u16]) -> Result<()> {
    let mut client = Client::connect(server)?;
    client.ensure_here(server, trusted_ports)?;
    client.enter(share.number)?;
    let is_done = client.empty(&share.mark)? || client.size()? == 0 || client.text(&["GET", KEY])?.is_some();
    ensure!(
        is_done,
        "it no longer has the mark of agentree. If nobody else uses it, empty it with: redis-cli -p {} -n {} FLUSHDB",
        share.port,
        share.number
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn owner<'a>(file: &'a Path, key: &'a str) -> Owner<'a> {
        Owner { file, tag: "3fa9", key, trusted_ports: &[] }
    }

    #[test]
    fn only_a_missing_checkout_of_the_same_repository_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing [1].json");
        let marks = [owner(dir.path(), "a1"), owner(&missing, "b2"), owner(&missing, "a1")].map(|owner| owner.mark());
        assert_eq!(marks.map(|mark| is_abandoned(&mark, "a1")), [false, false, true]);
        assert!(!is_abandoned("somebody else", "a1"));
    }

    // The tests below need a server: AGENTREE_TEST_REDIS=127.0.0.1:port cargo test -- --ignored redis_server
    // Each uses other databases of it, from 6 to 15.

    fn server() -> Server {
        let address = std::env::var("AGENTREE_TEST_REDIS").unwrap();
        let (host, port) = address.split_once(':').unwrap();
        Server { host: host.into(), port: port.parse().unwrap(), user: String::new(), password: None }
    }

    /// All numbers but these, which are emptied.
    fn others_than(numbers: &[u32]) -> BTreeMap<u32, String> {
        let mut client = Client::connect(&server()).unwrap();
        for number in numbers {
            client.enter(*number).unwrap();
            client.ask(&["FLUSHDB"]).unwrap();
        }
        (0..16).filter(|number| !numbers.contains(number)).map(|number| (number, "others".into())).collect()
    }

    /// Two files that describe checkouts.
    fn files(dir: &tempfile::TempDir) -> [PathBuf; 2] {
        ["a", "b"].map(|name| dir.path().join(name)).map(|path| std::fs::write(&path, "").map(|()| path).unwrap())
    }

    #[test]
    #[ignore = "needs a Redis server"]
    fn redis_server_gives_every_checkout_a_database_of_its_own() {
        let (server, dir) = (server(), tempfile::tempdir().unwrap());
        let ([a, b], taken) = (files(&dir), others_than(&[14, 15]));
        let first = claim(&server, 0, owner(&a, "key"), &taken).unwrap();
        let second = claim(&server, 0, owner(&b, "key"), &taken).unwrap();
        assert_eq!([first.number, second.number], [15, 14]);
        let error = claim(&server, 0, owner(&b, "key"), &taken).unwrap_err().to_string();
        let parts = ["taken: 15 by a; 14 by b; 13, ", " by others. To empty", "FLUSHDB"];
        assert!(parts.iter().all(|part| error.contains(part)), "{error}");
        release(&server, &first, &[]).unwrap();
        assert_eq!(claim(&server, 0, owner(&b, "key"), &taken).unwrap().number, 15);
    }

    #[test]
    #[ignore = "needs a Redis server"]
    fn redis_server_keeps_what_is_not_marked() {
        let (server, dir) = (server(), tempfile::tempdir().unwrap());
        let ([a, _], taken) = (files(&dir), others_than(&[13]));
        let share = claim(&server, 0, owner(&a, "key"), &taken).unwrap();
        let mut client = Client::connect(&server).unwrap();
        client.enter(13).unwrap();
        client.ask(&["FLUSHDB"]).unwrap();
        client.ask(&["SET", "theirs", "1"]).unwrap();
        assert!(claim(&server, 0, owner(&a, "key"), &taken).is_err());
        let error = release(&server, &share, &[]).unwrap_err().to_string();
        assert!(error.contains("-n 13 FLUSHDB"), "{error}");
        assert_eq!(client.text(&["GET", "theirs"]).unwrap().as_deref(), Some("1"));
        // Tests of the checkout have emptied it. It is still the same one.
        assert!(confirm(&server, &share, &[]).unwrap());
        release(&server, &share, &[]).unwrap();
        assert_eq!(client.size().unwrap(), 0);
    }

    #[test]
    #[ignore = "needs a Redis server"]
    fn redis_server_gives_an_abandoned_database_to_one_checkout_only() {
        let (server, dir) = (server(), tempfile::tempdir().unwrap());
        let ([a, b], taken) = (files(&dir), others_than(&[12]));
        let mut client = Client::connect(&server).unwrap();
        client.enter(12).unwrap();
        for _ in 0..50 {
            client.ask(&["SET", KEY, &owner(Path::new("/gone"), "key").mark()]).unwrap();
            let start = std::sync::Barrier::new(2);
            let shares = std::thread::scope(|scope| {
                let claim = |file| {
                    start.wait();
                    claim(&server, 0, owner(file, "key"), &taken).ok()
                };
                [&a, &b].map(|file| scope.spawn(move || claim(file))).map(|thread| thread.join().unwrap())
            });
            assert_eq!(shares.iter().flatten().count(), 1);
        }
        client.ask(&["SET", KEY, &owner(Path::new("/gone"), "of somebody else").mark()]).unwrap();
        assert!(claim(&server, 0, owner(&a, "key"), &taken).is_err());
        client.ask(&["FLUSHDB"]).unwrap();
    }

    #[test]
    #[ignore = "needs a Redis server"]
    fn redis_server_keeps_what_a_missing_checkout_has_left() {
        let (server, dir) = (server(), tempfile::tempdir().unwrap());
        let ([a, _], taken) = (files(&dir), others_than(&[10]));
        let mut client = Client::connect(&server).unwrap();
        client.enter(10).unwrap();
        client.ask(&["SET", "cart", "1"]).unwrap();
        client.ask(&["SET", KEY, &owner(Path::new("/gone.json"), "key").mark()]).unwrap();
        let error = claim(&server, 0, owner(&a, "key"), &taken).unwrap_err().to_string();
        assert!(error.contains("10 by gone; "), "{error}");
        assert_eq!(client.text(&["GET", "cart"]).unwrap().as_deref(), Some("1"));
        client.ask(&["FLUSHDB"]).unwrap();
    }

    #[test]
    #[ignore = "needs a Redis server"]
    fn redis_server_behind_a_tunnel_is_left_alone() {
        let (real, dir) = (server(), tempfile::tempdir().unwrap());
        let ([a, _], taken) = (files(&dir), others_than(&[11]));
        let near = place::testing::tunnel("127.0.0.1:0", (&real.host, real.port));
        let far = Server { port: near.port(), ..real };
        let us = owner(&a, "key");
        let is_refused = |error: anyhow::Error| error.to_string().contains("may lead to another machine");
        assert!(is_refused(claim(&far, 0, us, &taken).unwrap_err()));
        let trusted_ports = &[near.port()];
        let share = claim(&far, 0, Owner { trusted_ports, ..us }, &taken).unwrap();
        assert!(is_refused(confirm(&far, &share, &[]).unwrap_err()));
        assert!(is_refused(release(&far, &share, &[]).unwrap_err()));
        release(&far, &share, trusted_ports).unwrap();
    }
}
