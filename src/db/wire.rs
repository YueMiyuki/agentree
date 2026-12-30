//! A minimal Postgres client: connect, log in, run statements. Enough to manage databases without
//! needing `psql` on the machine.

use super::connect;
use crate::dotenv::Postgres;
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

/// An error that the server reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerError {
    /// Five characters that identify the kind of error, see appendix A of the Postgres manual.
    pub code: String,
    pub message: String,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerError {}

/// The code of a server error, or an empty string for other errors.
pub fn code_of(error: &anyhow::Error) -> &str {
    error.downcast_ref::<ServerError>().map_or("", |error| &error.code)
}

trait Stream: Read + Write {
    /// How long to wait for an answer.
    fn wait_for(&self, limit: Duration) -> std::io::Result<()>;

    /// The address of our end. A Unix socket has none.
    fn own_end(&self) -> Option<SocketAddr>;
}

impl Stream for TcpStream {
    fn wait_for(&self, limit: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(limit))
    }

    fn own_end(&self) -> Option<SocketAddr> {
        self.local_addr().ok()
    }
}

#[cfg(unix)]
impl Stream for std::os::unix::net::UnixStream {
    fn wait_for(&self, limit: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(limit))
    }

    fn own_end(&self) -> Option<SocketAddr> {
        None
    }
}

/// A server in a paused container accepts connections but never answers.
const LOGIN_LIMIT: Duration = Duration::from_secs(5);
/// Copying a large database takes a while.
const QUERY_LIMIT: Duration = Duration::from_secs(30 * 60);

pub type Row = Vec<Option<String>>;

pub struct Client {
    stream: Box<dyn Stream>,
}

fn open(host: &str, port: u16) -> Result<Box<dyn Stream>> {
    if host.starts_with('/') {
        #[cfg(unix)]
        {
            let path = Path::new(host).join(format!(".s.PGSQL.{port}"));
            return Ok(Box::new(std::os::unix::net::UnixStream::connect(path)?));
        }
        #[cfg(not(unix))]
        bail!("Unix sockets are not supported on this system: {}", Path::new(host).display());
    }
    Ok(Box::new(connect(host, port)?))
}

impl Client {
    /// Connects to one database of the server that `target` describes.
    pub fn connect(target: &Postgres, database: &str) -> Result<Self> {
        let stream = open(&target.host, target.port)
            .with_context(|| format!("Postgres does not answer on {}:{}", target.host, target.port))?;
        let mut client = Self { stream };
        client.stream.wait_for(LOGIN_LIMIT)?;
        client.log_in(target, database)?;
        client.stream.wait_for(QUERY_LIMIT)?;
        Ok(client)
    }

    fn log_in(&mut self, target: &Postgres, database: &str) -> Result<()> {
        let user = if target.user.is_empty() { default_user() } else { target.user.clone() };
        let mut hello = 196_608_u32.to_be_bytes().to_vec();
        for (name, value) in [("user", user.as_str()), ("database", database), ("application_name", "agentree")] {
            hello.extend_from_slice(name.as_bytes());
            hello.push(0);
            hello.extend_from_slice(value.as_bytes());
            hello.push(0);
        }
        hello.push(0);
        self.stream.write_all(&framed(None, &hello)?)?;

        let password = || {
            let given = target.password.clone().or_else(|| std::env::var("PGPASSWORD").ok());
            given.or_else(|| password_file(target, database, &user)).with_context(|| {
                format!(
                    "Postgres on {}:{} wants a password for {user}, and none is configured",
                    target.host, target.port
                )
            })
        };
        let mut scram = None;
        loop {
            let (kind, body) = self.receive()?;
            match (kind, body.first_chunk().map(|code| u32::from_be_bytes(*code))) {
                (b'R', Some(0)) => {}
                (b'R', Some(3)) => self.send_text(b'p', &password()?)?,
                (b'R', Some(5)) => {
                    let salt = body.get(4..8).context("bad login message from Postgres")?;
                    let inner = md5_hex(format!("{}{user}", password()?).as_bytes());
                    let outer = md5_hex(&[inner.as_bytes(), salt].concat());
                    self.send_text(b'p', &format!("md5{outer}"))?;
                }
                (b'R', Some(10)) => {
                    let offered = body[4..].split(|b| *b == 0).any(|name| name == b"SCRAM-SHA-256");
                    ensure!(offered, "Postgres wants a login method that agentree does not know");
                    let mut nonce = [0_u8; 18];
                    getrandom::fill(&mut nonce).map_err(|error| anyhow!("no random numbers: {error}"))?;
                    let exchange = Scram::new(&BASE64_STANDARD.encode(nonce), &password()?);
                    let first = exchange.first_message();
                    let mut message = b"SCRAM-SHA-256\0".to_vec();
                    message.extend_from_slice(&u32::try_from(first.len())?.to_be_bytes());
                    message.extend_from_slice(first.as_bytes());
                    self.stream.write_all(&framed(Some(b'p'), &message)?)?;
                    scram = Some(exchange);
                }
                (b'R', Some(11)) => {
                    let exchange = scram.as_mut().context("bad login message from Postgres")?;
                    let answer = exchange.answer(std::str::from_utf8(&body[4..])?)?;
                    self.stream.write_all(&framed(Some(b'p'), answer.as_bytes())?)?;
                }
                (b'R', Some(12)) => {
                    let exchange = scram.as_ref().context("bad login message from Postgres")?;
                    exchange.verify(std::str::from_utf8(&body[4..])?)?;
                }
                (b'R', _) => bail!("Postgres wants a login method that agentree does not know"),
                (b'E', _) => return Err(server_error(&body).into()),
                (b'Z', _) => return Ok(()),
                // Settings, the key for cancelling, notices.
                _ => {}
            }
        }
    }

    /// The address of our end of the connection. A Unix socket has none.
    pub fn own_end(&self) -> Option<SocketAddr> {
        self.stream.own_end()
    }

    /// Runs a statement and returns the rows as text.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Row>> {
        self.send_text(b'Q', sql)?;
        let mut rows = Vec::new();
        let mut failure = None;
        loop {
            let (kind, body) = self.receive()?;
            match kind {
                b'D' => rows.push(row(&body)?),
                b'E' => failure = Some(server_error(&body)),
                b'Z' => return failure.map_or(Ok(rows), |error| Err(error.into())),
                _ => {}
            }
        }
    }

    /// Runs a statement that returns at most one value.
    pub fn value(&mut self, sql: &str) -> Result<Option<String>> {
        Ok(self.query(sql)?.into_iter().next().and_then(|row| row.into_iter().next().flatten()))
    }

    fn send_text(&mut self, kind: u8, text: &str) -> Result<()> {
        let mut body = text.as_bytes().to_vec();
        body.push(0);
        Ok(self.stream.write_all(&framed(Some(kind), &body)?)?)
    }

    fn receive(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut head = [0_u8; 5];
        self.stream.read_exact(&mut head).map_err(|error| match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => {
                anyhow!("Postgres accepts connections but does not answer")
            }
            _ => anyhow!("Postgres closed the connection"),
        })?;
        let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        ensure!((4..1 << 30).contains(&length), "this does not look like a Postgres server");
        let mut body = vec![0; length - 4];
        self.stream.read_exact(&mut body).context("Postgres closed the connection")?;
        Ok((head[0], body))
    }
}

/// A message with its kind and length in front.
fn framed(kind: Option<u8>, body: &[u8]) -> Result<Vec<u8>> {
    let mut message: Vec<u8> = kind.into_iter().collect();
    message.extend_from_slice(&u32::try_from(body.len() + 4)?.to_be_bytes());
    message.extend_from_slice(body);
    Ok(message)
}

fn row(body: &[u8]) -> Result<Row> {
    let mut rest = body.get(2..).context("bad row from Postgres")?;
    let mut row = Vec::new();
    while let Some((length, after)) = rest.split_first_chunk() {
        let length = i32::from_be_bytes(*length);
        let Ok(length) = usize::try_from(length) else {
            row.push(None);
            rest = after;
            continue;
        };
        let (value, after) = after.split_at_checked(length).context("bad row from Postgres")?;
        row.push(Some(String::from_utf8_lossy(value).into_owned()));
        rest = after;
    }
    Ok(row)
}

fn server_error(body: &[u8]) -> ServerError {
    let field = |wanted: u8| {
        let found = body.split(|b| *b == 0).find_map(|field| field.split_first().filter(|(kind, _)| **kind == wanted));
        found.map(|(_, text)| String::from_utf8_lossy(text).into_owned()).unwrap_or_default()
    };
    ServerError { code: field(b'C'), message: field(b'M') }
}

fn default_user() -> String {
    ["PGUSER", "USER", "USERNAME"].iter().find_map(|name| std::env::var(name).ok()).unwrap_or_else(|| "postgres".into())
}

/// Looks up a password in `~/.pgpass` or the file that `PGPASSFILE` names.
fn password_file(target: &Postgres, database: &str, user: &str) -> Option<String> {
    let path = std::env::var_os("PGPASSFILE").map(Into::into).or_else(|| {
        let name = if cfg!(windows) { "postgresql\\pgpass.conf" } else { ".pgpass" };
        std::env::var_os(if cfg!(windows) { "APPDATA" } else { "HOME" }).map(|home| Path::new(&home).join(name))
    })?;
    find_password(&std::fs::read_to_string(path).ok()?, target, database, user)
}

fn find_password(text: &str, target: &Postgres, database: &str, user: &str) -> Option<String> {
    let port = target.port.to_string();
    let host = if target.host.starts_with('/') { "localhost" } else { &target.host };
    text.lines().filter(|line| !line.starts_with('#')).find_map(|line| {
        let mut fields = vec![String::new()];
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => fields.last_mut()?.extend(chars.next()),
                ':' if fields.len() < 5 => fields.push(String::new()),
                _ => fields.last_mut()?.push(c),
            }
        }
        let [of_host, of_port, of_database, of_user, password] = <[String; 5]>::try_from(fields).ok()?;
        let matches = [(of_host, host), (of_port, &port), (of_database, database), (of_user, user)]
            .iter()
            .all(|(pattern, value)| pattern == "*" || pattern == value);
        matches.then_some(password)
    })
}

fn md5_hex(data: &[u8]) -> String {
    md5::Md5::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|error| anyhow!("{error}"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

/// The client's side of a SCRAM-SHA-256 login (RFC 5802 and RFC 7677).
struct Scram {
    nonce: String,
    password: String,
    server_signature: Option<[u8; 32]>,
}

impl Scram {
    fn new(nonce: &str, password: &str) -> Self {
        Self { nonce: nonce.to_owned(), password: password.to_owned(), server_signature: None }
    }

    /// Without the header, which is not part of the signature. Postgres takes the user from the
    /// start of the connection and ignores the one here.
    fn first_message_bare(&self) -> String {
        format!("n=,r={}", self.nonce)
    }

    fn first_message(&self) -> String {
        format!("n,,{}", self.first_message_bare())
    }

    fn answer(&mut self, challenge: &str) -> Result<String> {
        let field = |name: char| {
            challenge
                .split(',')
                .find_map(|field| field.strip_prefix(name)?.strip_prefix('='))
                .context("bad login message from Postgres")
        };
        let nonce = field('r')?;
        ensure!(nonce.starts_with(&self.nonce), "the login answer is not from the server we asked");
        let salt = BASE64_STANDARD.decode(field('s')?)?;
        let rounds: u32 = field('i')?.parse()?;

        let mut block = hmac(self.password.as_bytes(), &[salt.as_slice(), &[0, 0, 0, 1]].concat())?;
        let mut salted = block;
        for _ in 1..rounds {
            block = hmac(self.password.as_bytes(), &block)?;
            salted.iter_mut().zip(block).for_each(|(a, b)| *a ^= b);
        }
        let client_key = hmac(&salted, b"Client Key")?;
        let without_proof = format!("c=biws,r={nonce}");
        let signed = format!("{},{challenge},{without_proof}", self.first_message_bare());
        let signature = hmac(&Sha256::digest(client_key), signed.as_bytes())?;
        let proof: Vec<u8> = client_key.iter().zip(signature).map(|(a, b)| a ^ b).collect();
        self.server_signature = Some(hmac(&hmac(&salted, b"Server Key")?, signed.as_bytes())?);
        Ok(format!("{without_proof},p={}", BASE64_STANDARD.encode(proof)))
    }

    fn verify(&self, last: &str) -> Result<()> {
        let given = BASE64_STANDARD.decode(last.strip_prefix("v=").context("Postgres refused the login")?)?;
        let expected = self.server_signature.context("bad login message from Postgres")?;
        ensure!(given == expected, "the server does not know the password it asked for");
        Ok(())
    }
}

/// Quotes a name for use in a statement.
pub fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes a text for use in a statement.
pub fn literal(text: &str) -> String {
    let quoted = format!("'{}'", text.replace('\'', "''"));
    // The prefix makes backslashes mean the same under every server setting.
    if text.contains('\\') { format!("E{}", quoted.replace('\\', "\\\\")) } else { quoted }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Postgres {
        Postgres { host: "localhost".into(), port: 5432, user: "me".into(), password: None, database: "app".into() }
    }

    /// The nonces, salt and result are those of the example in RFC 7677, except that Postgres wants an
    /// empty user name, so the proof was computed for this case with Python's hashlib.
    #[test]
    fn scram_answers_a_challenge_and_recognises_the_server() {
        let mut scram = Scram::new("rOprNGfwEbeRWgbNEkqO", "pencil");
        let challenge = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let answer = scram.answer(challenge).unwrap();
        assert_eq!(
            answer,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=qvT2SWdEH5Q06albL+hjSYuUhCG7VndFyzIb7CK4n9k="
        );
        scram.verify("v=3HO6Qt1M4MKJrmlKaoOqLAI0/0TV0HZe7J9H3MBtSOg=").unwrap();
    }

    #[test]
    fn scram_rejects_a_server_that_does_not_know_the_password() {
        let mut scram = Scram::new("abc", "pencil");
        scram.answer("r=abcdef,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096").unwrap();
        assert!(scram.verify("v=AAAA").is_err());
    }

    #[test]
    fn find_password_understands_wildcards_and_escapes() {
        let text = "# comment\nother:5432:*:me:no\nlocalhost:*:app:me:a\\:b\\\\c\n";
        assert_eq!(find_password(text, &target(), "app", "me").as_deref(), Some("a:b\\c"));
    }

    #[test]
    fn literal_escapes_quotes_and_backslashes() {
        assert_eq!(literal("a'b\\c"), "E'a''b\\\\c'");
    }

    #[test]
    fn row_tells_null_from_empty() {
        let body = [0, 2, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
        assert_eq!(row(&body).unwrap(), [None, Some(String::new())]);
    }
}
