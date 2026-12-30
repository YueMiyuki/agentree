//! Gives an environment its own copy of the databases that the main checkout uses.

mod place;
pub mod redis;
pub mod sqlite;
mod wire;

use crate::containers;
use crate::dotenv::Postgres;
use crate::state::now;
use anyhow::{Context, Result, anyhow, bail, ensure};
use place::Place;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use wire::{Client, code_of, identifier, literal};

const IN_USE: &str = "55006";
const NO_SUCH_DATABASE: &str = "3D000";
const NOT_ALLOWED: &str = "42501";

/// From this size on, Postgres copies files faster than it writes every page to its log.
const LARGE: u64 = 300 << 20;
/// Up to this size a snapshot is made again whenever the data has changed.
const SMALL: u64 = 64 << 20;
/// Longest name that we give a database. Postgres cuts off what is longer than 63 bytes, but settings can add something to
/// a name, as in `${DB_NAME}_test`.
const NAME_LIMIT: usize = 48;
/// How long to wait until a server accepts a connection, and for each answer of Redis.
const PATIENCE: Duration = Duration::from_secs(2);
/// The mark of everything that we make begins with this. See [`Owner::mark`].
const MARK: &str = "agentree: made for ";

/// A database that belongs to an environment. Contains no password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copy {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// The database in the main checkout.
    pub source: String,
    pub name: String,
    /// How it has come about. `None` if it is yet to come.
    #[serde(default)]
    pub origin: Option<Origin>,
}

/// How a database that belongs to an environment has come about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Copied,
    /// The project has made it itself, for example for its tests.
    Made,
}

impl Copy {
    /// Describes the copy called `name` of a database.
    pub fn of(original: &Postgres, name: &str) -> Self {
        Self {
            host: original.host.clone(),
            port: original.port,
            user: original.user.clone(),
            source: original.database.clone(),
            name: name.to_owned(),
            origin: None,
        }
    }

    /// Whether it is the one that [`Self::of`] describes.
    pub fn is_of(&self, original: &Postgres, name: &str) -> bool {
        *self == Self { origin: self.origin, ..Self::of(original, name) }
    }

    /// The original, if this is a copy for sure.
    pub fn original(&self) -> Option<&str> {
        (self.origin == Some(Origin::Copied)).then_some(&*self.source)
    }

    /// The logins that may delete it, best first: those for the address and the role with which it was made. The settings
    /// may have changed since then, so all other `known` ones for its port follow. The address counts more, because another
    /// server may answer at another one, and there the copy would seem to be gone already.
    pub fn logins(&self, known: &[Postgres]) -> Vec<Postgres> {
        let without_password = Postgres {
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            password: None,
            database: self.source.clone(),
        };
        let on_port = known.iter().filter(|login| login.port == self.port).cloned();
        let mut logins: Vec<Postgres> = on_port.chain([without_password]).collect();
        logins.sort_by_key(|login| (login.host != self.host, login.user != self.user, login.password.is_none()));
        logins
    }

    /// Stays the same as long as nobody writes to the copy, see [`writes`]. Fails if the server does not answer. `known` are
    /// logins, as above.
    pub fn writes(&self, known: &[Postgres]) -> Result<String> {
        with_any(&self.logins(known), |login| match Client::connect(login, &self.name) {
            Ok(mut client) => writes(&mut client),
            // The project may still make it.
            Err(error) if code_of(&error) == NO_SUCH_DATABASE => Ok("no database".to_owned()),
            Err(error) => Err(error),
        })
    }
}

/// How a copy came about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Copied,
    /// There is one from before, and somebody may have worked with it.
    Kept,
    /// There is one that the project has made itself.
    Own,
    /// The original was in use, so the copy is from an earlier state of it.
    FromSnapshot {
        age: Duration,
    },
    /// There is no original, so there is nothing to copy.
    NoOriginal,
}

/// Whom a copy belongs to.
#[derive(Debug, Clone, Copy)]
pub struct Owner<'a> {
    /// The file that describes the checkout.
    pub file: &'a Path,
    /// Tells the checkout from earlier ones that had the same file.
    pub tag: &'a str,
    /// Tells databases of this repository on this system from all others.
    pub key: &'a str,
    /// Ports on this machine that may be used although it is not clear where they lead.
    pub trusted_ports: &'a [u16],
}

impl Owner<'_> {
    /// What stands in everything that belongs to the checkout.
    fn mark(&self) -> String {
        format!("{MARK}{} [{} {}]", self.file.display(), self.key, self.tag)
    }

    /// Whether a database belongs to the checkout, judged by its name and its comment. Commands such as `rails db:reset`
    /// make it anew without our mark, but nobody else knows the random digits in its name.
    fn has(&self, name: &str, comment: &str) -> bool {
        let is_ours = if comment.starts_with(MARK) {
            comment.ends_with(&format!(" [{} {}]", self.key, self.tag))
        } else {
            name.contains(self.tag)
        };
        is_ours && !self.tag.is_empty()
    }
}

/// Name of the copy of a database for the environment with the given suffix.
pub fn name_for(source: &str, suffix: &str) -> String {
    if source.len() + suffix.len() <= NAME_LIMIT {
        return format!("{source}{suffix}");
    }
    // Two long names may differ only at the end.
    let hash: String = Sha256::digest(source).iter().take(4).map(|byte| format!("{byte:02x}")).collect();
    let mut room = NAME_LIMIT.saturating_sub(suffix.len() + hash.len() + 1);
    while !source.is_char_boundary(room) {
        room -= 1;
    }
    format!("{}_{hash}{suffix}", &source[..room])
}

/// Connects to a server at the first of its addresses that accepts it.
fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let mut last = anyhow!("{host} has no address");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, PATIENCE) {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                return Ok(stream);
            }
            Err(error) => last = error.into(),
        }
    }
    Err(last)
}

/// Connects to a database other than `busy`, because one cannot copy or delete the database one is
/// connected to.
fn connect_beside(target: &Postgres, busy: &str) -> Result<Client> {
    let mut last = None;
    for database in ["postgres", "template1"].into_iter().filter(|name| *name != busy) {
        match Client::connect(target, database) {
            Ok(client) => return Ok(client),
            Err(error) if matches!(code_of(&error), NO_SUCH_DATABASE | NOT_ALLOWED) => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no database to connect to")))
}

/// Does something with the first login for which it succeeds. If there is none, the error is that of the first one.
pub fn with_any<'a, T>(
    logins: impl IntoIterator<Item = &'a Postgres>,
    action: impl Fn(&Postgres) -> Result<T>,
) -> Result<T> {
    let mut first = None;
    for login in logins {
        match action(login) {
            Ok(done) => return Ok(done),
            Err(error) => first = first.or(Some(error)),
        }
    }
    Err(first.unwrap_or_else(|| anyhow::anyhow!("nobody has said how to log in")))
}

/// Whether an address is that of a Postgres server that lets us in and has the database.
pub fn has_database(target: &Postgres) -> bool {
    // Not the database itself, because it could not be copied while we are connected to it.
    connect_beside(target, &target.database)
        .and_then(|mut client| comment_of(&mut client, &target.database))
        .is_ok_and(|found| found.is_some())
}

/// Finds the server that we are connected to, before we change anything there. Fails if it may be on another machine.
fn ensure_here(admin: &mut Client, target: &Postgres, trusted_ports: &[u16]) -> Result<Place> {
    let sql = "SELECT host(inet_client_addr()), inet_client_port(), pg_backend_pid(), \
               extract(epoch FROM pg_postmaster_start_time())";
    let row = admin.query(sql)?.pop().unwrap_or_default();
    let (client, run) = match &row[..] {
        [Some(address), Some(port), _, Some(run)] => {
            (place::Client::At((address.parse::<IpAddr>()?, port.parse()?).into()), run.clone())
        }
        [_, _, Some(pid), Some(run)] => (place::Client::OnSocketOf(pid.parse()?), run.clone()),
        _ => bail!("this is not a Postgres server that agentree knows"),
    };
    let own_end = admin.own_end();
    place::find(&place::Seen { host: &target.host, port: target.port, own_end, client, run }, trusted_ports)
}

/// Makes `name` a copy of the database that `target` describes, unless there is one already. A copy gets this name when
/// it is complete, and then belongs to whoever works with it. So it is never replaced.
pub fn provide(target: &Postgres, name: &str, owner: Owner) -> Result<Outcome> {
    let source = target.database.as_str();
    ensure!(name != source, "a database cannot be a copy of itself");
    let mut admin = connect_beside(target, source)?;
    let place = ensure_here(&mut admin, target, owner.trusted_ports)?;
    if let Some(comment) = comment_of(&mut admin, name)? {
        ensure!(owner.has(name, &comment), "there is a database {name} already. Its comment says: {comment}");
        return Ok(if comment.starts_with(MARK) { Outcome::Kept } else { Outcome::Own });
    }
    copy(&mut admin, target, &place, name, owner).or_else(|error| explain_refusal(&mut admin, source, error))
}

/// Copies a database directly or, if somebody uses it, by way of a snapshot.
fn copy(admin: &mut Client, target: &Postgres, place: &Place, name: &str, owner: Owner) -> Result<Outcome> {
    let source = target.database.as_str();
    let size = format!("SELECT pg_database_size(oid) FROM pg_database WHERE datname = {}", literal(source));
    let Some(size) = admin.value(&size)? else {
        return Ok(Outcome::NoOriginal);
    };
    let size: u64 = size.parse().unwrap_or(0);
    // Postgres would wait five seconds for the sessions to end before it gives up.
    let users = format!(
        "SELECT string_agg(DISTINCT coalesce(nullif(application_name, ''), usename, 'unknown'), ', ') \
         FROM pg_stat_activity WHERE datname = {} AND backend_type IS DISTINCT FROM 'autovacuum worker'",
        literal(source)
    );
    let users = admin.value(&users)?;
    if users.is_none() {
        match create(admin, source, source, name, size, owner) {
            Err(error) if code_of(&error) == IN_USE => {}
            result => return result.map(|()| Outcome::Copied),
        }
    }
    let in_use = || {
        let users = users.as_deref().unwrap_or("another program");
        format!(
            "{source} is in use by {users}. Stop that, and it is copied directly. Copying it with pg_dump has failed"
        )
    };
    let _turn = take_turn(target)?;
    let age = snapshot(target, place, admin, size, owner.key).with_context(in_use)?;
    create(admin, &snapshot_name(source), source, name, size, owner)?;
    Ok(Outcome::FromSnapshot { age })
}

/// The comment of a database. `None` if there is no such database.
fn comment_of(admin: &mut Client, name: &str) -> Result<Option<String>> {
    let comment = "SELECT coalesce(shobj_description(oid, 'pg_database'), '') FROM pg_database WHERE datname = ";
    admin.value(&format!("{comment}{}", literal(name)))
}

/// Replaces the error by the remedy if the role may not create databases, or not copy the database `source`: that has to
/// belong to the role or to a group of it.
fn explain_refusal<T>(admin: &mut Client, source: &str, error: anyhow::Error) -> Result<T> {
    let missing = format!(
        "SELECT rolname, rolcreatedb, pg_get_userbyid(datdba) FROM pg_roles, pg_database \
         WHERE rolname = current_user AND NOT rolsuper AND datname = {} \
           AND NOT (rolcreatedb AND pg_has_role(datdba, 'USAGE'))",
        literal(source)
    );
    let missing = admin.query(&missing).ok().filter(|_| code_of(&error) == NOT_ALLOWED).and_then(|mut rows| rows.pop());
    let Some([Some(role), Some(may_create), Some(owner)]) = missing.as_deref() else {
        return Err(error);
    };
    let quoted = identifier(role);
    if may_create == "t" {
        let group = identifier(owner);
        bail!("the role {role} may not copy what belongs to {owner}; allow it with: GRANT {group} TO {quoted}")
    }
    bail!("the role {role} may not create databases; allow it with: ALTER ROLE {quoted} CREATEDB")
}

/// The name of a database until it is complete. The key of the repository in it proves that it is ours, so what an
/// interrupted preparation has left behind can be deleted.
fn draft_name(name: &str, key: &str) -> String {
    name_for(name, &format!("_{key}"))
}

/// Whether the server is making the database of this name. It goes on with that even if the program that has asked for it
/// was killed.
fn is_being_made(admin: &mut Client, name: &str) -> Result<bool> {
    let statement = format!("CREATE DATABASE {} ", identifier(name));
    let sql = "SELECT 1 FROM pg_stat_activity WHERE state = 'active' AND strpos(query, ";
    Ok(admin.value(&format!("{sql}{}) = 1 LIMIT 1", literal(&statement)))?.is_some())
}

/// Deletes what an interrupted preparation has left behind.
fn drop_draft(admin: &mut Client, draft: &str) -> Result<()> {
    while is_being_made(admin, draft)? {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop_with(admin, draft)
}

/// Runs `CREATE DATABASE … TEMPLATE` in the fastest way the server offers. `template` is the database `original` itself or
/// a snapshot of it, which does not know who may do what with the original.
fn create(admin: &mut Client, template: &str, original: &str, name: &str, size: u64, for_whom: Owner) -> Result<()> {
    let version = version(admin)?;
    let draft = draft_name(name, for_whom.key);
    let mut sql = format!("CREATE DATABASE {} TEMPLATE {}", identifier(&draft), identifier(template));
    if version >= 150_000 {
        // Postgres refuses to copy a database that was made with another version of the system's sort orders,
        // which happens when its container is updated. The copy is as good as the original.
        let collation = format!("SELECT datcollversion FROM pg_database WHERE datname = {}", literal(template));
        if let Some(version) = admin.value(&collation)? {
            sql.push_str(&format!(" COLLATION_VERSION {}", literal(&version)));
        }
    }
    if version >= 150_000 && size >= LARGE {
        sql.push_str(" STRATEGY FILE_COPY");
        let can_clone = "SELECT 1 FROM pg_settings WHERE name = 'file_copy_method' AND 'clone' = ANY (enumvals)";
        if version >= 180_000 && admin.value(can_clone)?.is_some() {
            // Falls back to a normal copy inside the server if its file system cannot share blocks.
            admin.query("SET file_copy_method = clone")?;
        }
    }
    let owner = format!(
        "SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = {} AND pg_get_userbyid(datdba) <> current_user",
        literal(original)
    );
    let owner = admin.value(&owner)?.map(|owner| format!(" OWNER {}", identifier(&owner)));
    drop_draft(admin, &draft)?;
    match admin.query(&format!("{sql}{}", owner.as_deref().unwrap_or_default())) {
        // Only an administrator may give a database to another role.
        Err(error) if code_of(&error) == NOT_ALLOWED && owner.is_some() => admin.query(&sql)?,
        result => result?,
    };
    let mut complete = || {
        admin.query(&format!("COMMENT ON DATABASE {} IS {}", identifier(&draft), literal(&for_whom.mark())))?;
        copy_settings(admin, original, &draft)?;
        copy_rights(admin, original, &draft)?;
        admin.query(&format!("ALTER DATABASE {} RENAME TO {}", identifier(&draft), identifier(name))).map(drop)
    };
    complete().inspect_err(|_| drop(drop_with(admin, &draft)))
}

fn version(admin: &mut Client) -> Result<u32> {
    let text = admin.value("SHOW server_version_num")?.unwrap_or_default();
    text.parse().context("this is not a Postgres server that agentree knows")
}

/// Copies settings made with `ALTER DATABASE … SET` and `ALTER ROLE … IN DATABASE … SET`, which Postgres
/// leaves out.
fn copy_settings(admin: &mut Client, source: &str, name: &str) -> Result<()> {
    /// Settings whose stored value is already a list of quoted names.
    const LISTS: [&str; 4] =
        ["search_path", "temp_tablespaces", "session_preload_libraries", "local_preload_libraries"];
    let sql = format!(
        "SELECT unnest(setconfig), CASE setrole WHEN 0 THEN NULL ELSE pg_get_userbyid(setrole) END \
         FROM pg_db_role_setting JOIN pg_database d ON d.oid = setdatabase WHERE datname = {}",
        literal(source)
    );
    for row in admin.query(&sql)? {
        let [Some(setting), role] = &row[..] else {
            continue;
        };
        let Some((key, value)) = setting.split_once('=') else {
            continue;
        };
        let value = if LISTS.contains(&key) && !value.is_empty() { value.to_owned() } else { literal(value) };
        let key = key.split('.').map(identifier).collect::<Vec<_>>().join(".");
        let whose = role.as_ref().map_or_else(String::new, |role| format!("ROLE {} IN ", identifier(role)));
        ignore_refusal(admin.query(&format!("ALTER {whose}DATABASE {} SET {key} TO {value}", identifier(name))))?;
    }
    Ok(())
}

/// Copies who may use a database, which Postgres leaves out as well.
fn copy_rights(admin: &mut Client, source: &str, name: &str) -> Result<()> {
    let (source, name) = (literal(source), literal(name));
    // Everybody may connect to a new database. This has to be taken back first, and REVOKE comes last in the alphabet.
    let sql = format!(
        "SELECT format('REVOKE ALL ON DATABASE %I FROM PUBLIC', {name}) \
           FROM pg_database WHERE datname = {source} AND datacl IS NOT NULL \
         UNION SELECT format('GRANT %s ON DATABASE %I TO %s', privilege_type, {name}, \
                CASE grantee WHEN 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(grantee)) END) \
           FROM pg_database, aclexplode(datacl) \
          WHERE datname = {source} AND grantee <> (SELECT datdba FROM pg_database WHERE datname = {name}) \
         ORDER BY 1 DESC"
    );
    for statement in admin.query(&sql)?.into_iter().flatten().flatten() {
        ignore_refusal(admin.query(&statement))?;
    }
    Ok(())
}

/// Some settings and rights are for administrators only. The copy can be used without them.
fn ignore_refusal<T>(result: Result<T>) -> Result<()> {
    match result {
        Err(error) if code_of(&error) == NOT_ALLOWED => Ok(()),
        result => result.map(drop),
    }
}

/// Deletes a database of a checkout. It does not matter if it is gone already. Fails if it belongs to somebody else, or if
/// this seems to be another server than before: it does not have the database `original` either, of which `name` is a copy
/// for sure.
pub fn discard(target: &Postgres, name: &str, original: Option<&str>, owner: Owner) -> Result<()> {
    let mut admin = connect_beside(target, name)?;
    ensure_here(&mut admin, target, owner.trusted_ports)?;
    drop_draft(&mut admin, &draft_name(name, owner.key))?;
    let Some(comment) = comment_of(&mut admin, name)? else {
        if let Some(original) = original {
            let is_there = comment_of(&mut admin, original)?.is_some();
            ensure!(
                is_there,
                "the server at port {} has neither it nor {original}, of which it is a copy",
                target.port
            );
        }
        return Ok(());
    };
    ensure!(
        owner.has(name, &comment),
        "it was not made by agentree for this checkout. If nobody needs it, delete it with: DROP DATABASE {}",
        identifier(name)
    );
    drop_with(&mut admin, name)
}

fn drop_with(admin: &mut Client, name: &str) -> Result<()> {
    let mut sql = format!("DROP DATABASE IF EXISTS {}", identifier(name));
    if version(admin)? >= 130_000 {
        sql.push_str(" WITH (FORCE)");
    } else {
        end_sessions(admin, name)?;
    }
    admin.query(&sql).map(drop)
}

/// Ends all sessions on a database that is ours.
fn end_sessions(admin: &mut Client, name: &str) -> Result<()> {
    let sql = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = ";
    admin.query(&format!("{sql}{}", literal(name))).map(drop)
}

fn snapshot_name(source: &str) -> String {
    name_for(source, "_agentree")
}

/// What we remember about a snapshot, stored as the comment of its database.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    /// Seconds since 1970.
    made: u64,
    /// See [`writes`].
    writes: String,
    /// Hash of all tables, columns, indexes and constraints of the original.
    schema: String,
}

/// Waits until nobody else works with the snapshot of a database, and lets others wait until the connection is closed. The
/// lock belongs to a transaction, because a pool of connections would keep that of a session.
fn take_turn(target: &Postgres) -> Result<Client> {
    let mut client = connect_beside(target, &target.database)?;
    client.query("BEGIN")?;
    let name = literal(&snapshot_name(&target.database));
    client.query(&format!("SELECT pg_advisory_xact_lock(hashtext({name}))"))?;
    Ok(client)
}

/// Makes sure that there is a usable snapshot of a database that is in use, and returns its age.
///
/// The schema of the snapshot is always current. The data may be older if the database is large.
fn snapshot(target: &Postgres, place: &Place, admin: &mut Client, size: u64, key: &str) -> Result<Duration> {
    let name = snapshot_name(&target.database);
    let existing = comment_of(admin, &name)?.map(|comment| serde_json::from_str::<Snapshot>(&comment).ok());
    ensure!(existing != Some(None), "there is a database {name} already, and agentree has not made it");
    let current = describe(target)?;
    if let Some(existing) = existing.flatten().filter(|existing| existing.schema == current.schema) {
        if existing.writes == current.writes {
            return Ok(Duration::ZERO);
        }
        if size > SMALL {
            // Even if it was made a moment ago, something is missing in it.
            return Ok(Duration::from_secs(current.made.saturating_sub(existing.made).max(1)));
        }
    }
    build_snapshot(target, place, admin, &name, key, &current)?;
    Ok(Duration::ZERO)
}

/// How much was ever written to the database of a connection, and since when the server counts that: after a crash, it begins
/// anew. If this is the same as before, nothing has changed. It never is while somebody is at work there.
fn writes(client: &mut Client) -> Result<String> {
    // The server learns what a session has written when that has rested for ten seconds, and before version 15 not until
    // its next statement. When a session is gone, everything of it is counted, so the sessions must come first. System
    // tables count because of functions and the like, but not those with statistics, which the server collects on its own,
    // nor those that all databases share.
    let sql = "SELECT CASE WHEN NOT current_setting('track_counts')::bool OR EXISTS (
            SELECT FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()
               AND backend_type IS DISTINCT FROM 'autovacuum worker'
               AND (state IS DISTINCT FROM 'idle' OR state_change > now() - interval '11 seconds'
                    OR current_setting('server_version_num')::int < 150000)
        ) THEN 'unknown at ' || clock_timestamp() ELSE (SELECT format('%s since %s',
            sum(pg_stat_get_tuples_inserted(oid) + pg_stat_get_tuples_updated(oid) + pg_stat_get_tuples_deleted(oid)),
            (SELECT stats_reset FROM pg_stat_bgwriter))
          FROM pg_class
         WHERE NOT relisshared AND relnamespace <> 'pg_toast'::regnamespace AND relname !~ '^pg_statistic') END";
    client.value(sql)?.context("the server does not say what was written")
}

fn describe(target: &Postgres) -> Result<Snapshot> {
    let mut client = Client::connect(target, &target.database)?;
    let schema = "SELECT md5(string_agg(line, E'\\n' ORDER BY line)) FROM (
        SELECT format('%s %s %s %s %s', c.oid, c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull) AS line
          FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE a.attnum > 0 AND NOT a.attisdropped AND n.nspname !~ '^(pg_|information_schema$)'
        UNION ALL SELECT pg_get_constraintdef(oid) FROM pg_constraint
        UNION ALL SELECT format('%s %s %s', oid, proname, md5(prosrc)) FROM pg_proc WHERE oid >= 16384
        UNION ALL SELECT format('%s %s', enumtypid, enumlabel) FROM pg_enum) lines";
    Ok(Snapshot { made: now(), writes: writes(&mut client)?, schema: client.value(schema)?.unwrap_or_default() })
}

/// Copies the original with `pg_dump`, which works while others use it.
fn build_snapshot(
    target: &Postgres,
    place: &Place,
    admin: &mut Client,
    name: &str,
    key: &str,
    about: &Snapshot,
) -> Result<()> {
    let tools = Tools::find(place, target.port, version(admin)? / 10_000)?;
    let draft = draft_name(name, key);
    drop_draft(admin, &draft)?;
    // How a database sorts text can only be chosen when it is made. The columns differ from version to version.
    let sql = format!(
        "SELECT format('CREATE DATABASE %s TEMPLATE template0 ENCODING %L LC_COLLATE %L LC_CTYPE %L', {}, \
                pg_encoding_to_char(encoding), datcollate, datctype) || CASE j->>'datlocprovider' \
                WHEN 'i' THEN ' LOCALE_PROVIDER icu ICU_LOCALE ' || \
                    quote_literal(coalesce(j->>'datlocale', j->>'daticulocale')) || \
                    coalesce(' ICU_RULES ' || quote_literal(j->>'daticurules'), '') \
                WHEN 'b' THEN ' LOCALE_PROVIDER builtin BUILTIN_LOCALE ' || quote_literal(j->>'datlocale') \
                WHEN 'c' THEN ' LOCALE_PROVIDER libc' ELSE '' END \
           FROM pg_database d, to_jsonb(d) j WHERE datname = {}",
        literal(&identifier(&draft)),
        literal(&target.database)
    );
    let sql = admin.value(&sql)?.context("the database has disappeared")?;
    admin.query(&sql)?;
    let mut complete = || {
        tools.copy(target, &draft)?;
        let (new, old) = (identifier(&draft), identifier(name));
        admin.query(&format!("COMMENT ON DATABASE {new} IS {}", literal(&serde_json::to_string(about)?)))?;
        // Nobody can connect, so it can always be copied.
        admin.query(&format!("ALTER DATABASE {new} ALLOW_CONNECTIONS false"))?;
        // That of psql may be kept by a pool of connections.
        end_sessions(admin, &draft)?;
        drop_with(admin, name)?;
        admin.query(&format!("ALTER DATABASE {new} RENAME TO {old}")).map(drop)
    };
    complete().inspect_err(|_| drop(drop_with(admin, &draft)))
}

/// Where to run `pg_dump` and `psql`. They must not be older than the server.
enum Tools {
    /// In the container that runs the server.
    Container(String),
    /// On this machine, in this directory or, if empty, in `PATH`.
    Here(PathBuf),
}

impl Tools {
    fn find(place: &Place, port: u16, major: u32) -> Result<Self> {
        if let Place::Container(id) = place {
            return Ok(Self::Container(id.clone()));
        }
        // First those of the same version as the server.
        let places = [
            format!("/opt/homebrew/opt/postgresql@{major}/bin"),
            format!("/usr/local/opt/postgresql@{major}/bin"),
            format!("/usr/lib/postgresql/{major}/bin"),
            format!("/usr/pgsql-{major}/bin"),
            format!("/Applications/Postgres.app/Contents/Versions/{major}/bin"),
            format!(r"C:\Program Files\PostgreSQL\{major}\bin"),
            String::new(),
        ];
        let is_new_enough = |dir: &PathBuf| {
            let output = Command::new(dir.join("pg_dump")).arg("--version").stdin(Stdio::null()).output();
            let text = output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
            let number = text.split_whitespace().find_map(|word| word.split('.').next()?.parse::<u32>().ok());
            number.is_some_and(|number| number >= major)
        };
        let found = places.into_iter().map(PathBuf::from).find(is_new_enough).map(Self::Here);
        let in_container = || match place {
            Place::Trusted(client) => containers::behind(port, *client).map(Self::Container),
            _ => None,
        };
        found.or_else(in_container).with_context(|| format!("there is no pg_dump of version {major} or newer"))
    }

    fn command(&self, target: &Postgres, program: &str) -> Result<Command> {
        let mut command = match self {
            Self::Container(id) => containers::command_in(id, &["PGPASSWORD"], program)?,
            Self::Here(dir) => {
                let mut command = Command::new(dir.join(program));
                command.args(["-h", &target.host, "-p", &target.port.to_string()]);
                command
            }
        };
        if !target.user.is_empty() {
            command.args(["-U", &target.user]);
        }
        if let Some(password) = &target.password {
            command.env("PGPASSWORD", password);
        }
        Ok(command)
    }

    /// Copies the contents of the original into the empty database `to`.
    fn copy(&self, target: &Postgres, to: &str) -> Result<()> {
        let mut dump = self
            .command(target, "pg_dump")?
            // Whoever holds a lock on a table for long would make us wait.
            .args(["--no-password", "--lock-wait-timeout=2s", "--no-subscriptions", "-d", &target.database])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run pg_dump")?;
        let mut restore = self
            .command(target, "psql")?
            .args([
                "--no-password",
                "--no-psqlrc",
                "--quiet",
                "--single-transaction",
                "-v",
                "ON_ERROR_STOP=1",
                "-d",
                to,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run psql")?;
        let (from, into) = (dump.stdout.take(), restore.stdin.take());
        let (from, into) = (from.context("cannot read from pg_dump")?, into.context("cannot write to psql")?);
        // If this fails, one of them has ended early and says why.
        let passing = std::thread::spawn(move || drop(pass_on(from, into)));
        let restore = restore.wait_with_output()?;
        let _ = passing.join();
        // If psql ends early, pg_dump fails as well.
        for (name, output) in [("psql", restore), ("pg_dump", dump.wait_with_output()?)] {
            if !output.status.success() {
                bail!("{name} failed: {}", String::from_utf8_lossy(&output.stderr).trim());
            }
        }
        Ok(())
    }
}

/// Passes a dump on, without a setting at its beginning that `pg_dump` writes from version 17 on and that older servers
/// refuse.
fn pass_on(from: impl Read, mut to: impl Write) -> std::io::Result<()> {
    let (mut from, mut line) = (BufReader::new(from), Vec::new());
    while from.read_until(b'\n', &mut line)? > 0 {
        if !line.starts_with(b"SET transaction_timeout ") {
            to.write_all(&line)?;
        }
        // The one after it. What follows may be long, and lines of data may look like anything.
        if line.starts_with(b"SET client_encoding ") {
            break;
        }
        line.clear();
    }
    std::io::copy(&mut from, &mut to)?;
    // Without statistics, every copy would be slow until the server gets round to it.
    to.write_all(b"ANALYZE;\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_for_appends_the_suffix() {
        assert_eq!(name_for("shop_dev", "_20010"), "shop_dev_20010");
    }

    #[test]
    fn name_for_shortens_long_names_between_characters() {
        let name = name_for(&"ü".repeat(40), "_20010");
        assert!(name.len() <= NAME_LIMIT && name.starts_with("üü") && name.ends_with("_20010"), "{name}");
    }

    #[test]
    fn name_for_tells_long_names_apart_that_begin_alike() {
        let (a, b) = (format!("{}a", "x".repeat(60)), format!("{}b", "x".repeat(60)));
        assert_ne!(name_for(&a, "_20010"), name_for(&b, "_20010"));
    }

    #[test]
    fn a_database_belongs_to_a_checkout_by_its_mark_or_by_the_digits_in_its_name() {
        let owner = Owner { file: Path::new("/a.json"), tag: "3fa9", key: "a1", trusted_ports: &[] };
        let other = Owner { key: "b2", ..owner }.mark();
        // In the settings, `${NAME}_test` makes the last one of another name.
        let is_ours = [("shop_1", &*owner.mark()), ("shop_1_3fa9", ""), ("shop_1_3fa9_test", "")];
        assert_eq!(is_ours.map(|(name, comment)| owner.has(name, comment)), [true; 3]);
        assert_eq!(
            [("shop_1", ""), ("shop_1_3fa9", &other)].map(|(name, comment)| owner.has(name, comment)),
            [false; 2]
        );
        assert!(!Owner { tag: "", ..owner }.has("shop_1", ""));
    }

    #[test]
    fn a_dump_is_passed_on_without_the_setting_that_older_servers_refuse() {
        let dump = |timeout: &str| {
            format!(
                "--\nSET lock_timeout = 0;\n{timeout}SET client_encoding = 'UTF8';\nCOPY a FROM stdin;\n{LINE}\\.\n"
            )
        };
        const LINE: &str = "SET transaction_timeout = 0;\n";
        for timeout in ["", LINE] {
            let mut passed = Vec::new();
            pass_on(dump(timeout).as_bytes(), &mut passed).unwrap();
            assert_eq!(String::from_utf8(passed).unwrap(), dump("") + "ANALYZE;\n");
        }
    }

    fn login(host: &str, user: &str, password: Option<&str>) -> Postgres {
        let password = password.map(str::to_owned);
        Postgres { host: host.into(), port: 5432, user: user.into(), password, database: "shop".into() }
    }

    #[test]
    fn a_copy_is_deleted_on_the_server_that_has_it() {
        let copy = Copy::of(&login("::1", "app", None), "shop_20010");
        let known =
            [login("127.0.0.1", "app", Some("a")), login("::1", "admin", Some("b")), login("::1", "app", Some("c"))];
        let passwords: Vec<_> = copy.logins(&known).into_iter().map(|login| login.password).collect();
        assert_eq!(passwords, [Some("c".to_owned()), None, Some("b".to_owned()), Some("a".to_owned())]);
    }

    #[test]
    fn the_first_login_that_is_not_refused_is_used() {
        let logins = ["app", "owner", "admin"].map(|user| login("localhost", user, None));
        let refuse_app = |login: &Postgres| {
            ensure!(login.user != "app", "app is refused");
            Ok(login.user.clone())
        };
        assert_eq!(with_any(&logins, refuse_app).unwrap(), "owner");
        let nobody = |login: &Postgres| -> Result<()> { bail!("{} is refused", login.user) };
        assert_eq!(with_any(&logins, nobody).unwrap_err().to_string(), "app is refused");
    }

    /// The tests below need a server: AGENTREE_TEST_POSTGRES=postgres://postgres:pw@127.0.0.1:port/postgres
    /// cargo test -- --ignored postgres_server
    mod postgres_server {
        use super::*;
        use crate::dotenv::{databases, variables};

        fn owner() -> Owner<'static> {
            Owner { file: Path::new("/test"), tag: "3fa9", key: "test", trusted_ports: &[] }
        }

        struct Fixture {
            target: Postgres,
            name: String,
        }

        impl Fixture {
            /// Creates a database with one table of two rows and a setting of its own.
            fn new(source: &str) -> Self {
                let url = std::env::var("AGENTREE_TEST_POSTGRES").unwrap();
                let (_, (mut target, _)) = databases(&variables(&format!("U={url}"))).pop_first().unwrap();
                let mut admin = Client::connect(&target, "postgres").unwrap();
                let name = name_for(source, "_1_3fa9");
                for name in [source, &snapshot_name(source), &name, &draft_name(&name, "test")] {
                    drop_with(&mut admin, name).unwrap();
                }
                admin.query(&format!("CREATE DATABASE {}", identifier(source))).unwrap();
                let settings = [("search_path", "app, public"), ("app.motto", "'it''s \\ fine'")];
                for (key, value) in settings {
                    admin.query(&format!("ALTER DATABASE {} SET {key} TO {value}", identifier(source))).unwrap();
                }
                target.database = source.to_owned();
                let fixture = Self { target, name };
                fixture.client(source).query("CREATE TABLE public.t AS SELECT generate_series(1, 2) AS n").unwrap();
                fixture
            }

            fn client(&self, database: &str) -> Client {
                Client::connect(&self.target, database).unwrap()
            }

            fn provide(&self) -> Result<Outcome> {
                super::super::provide(&self.target, &self.name, owner())
            }

            fn discard(&self) -> Result<()> {
                super::super::discard(&self.target, &self.name, Some(&self.target.database), owner())
            }

            fn count(&self) -> String {
                self.client(&self.name).value("SELECT count(*) FROM public.t").unwrap().unwrap()
            }
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn everything_that_somebody_writes_to_a_copy_is_noticed_but_nothing_that_the_server_does_on_its_own() {
            let fixture = Fixture::new("agentree test writes");
            let copy = Copy::of(&fixture.target, &fixture.name);
            let writes = || copy.writes(std::slice::from_ref(&fixture.target)).unwrap();
            let run = |sql: &str| drop(fixture.client(&fixture.name).query(sql).unwrap());
            // Before version 15, the server counts twice a second.
            let becomes = |is_right: &dyn Fn(&str) -> bool| {
                (0..60).any(|_| {
                    std::thread::sleep(Duration::from_millis(20));
                    is_right(&writes())
                })
            };
            let missing = writes();
            fixture.provide().unwrap();
            assert!(becomes(&|now| now != missing));
            let first = writes();
            run("SELECT n FROM public.t; ANALYZE");
            assert!(becomes(&|now| now == first));
            for sql in ["INSERT INTO public.t VALUES (3)", "CREATE TABLE public.empty (n int)", "TRUNCATE public.t"] {
                let before = writes();
                run(sql);
                assert!(becomes(&|now| now != before), "{sql}");
            }
            let _user = fixture.client(&fixture.name);
            assert_ne!(writes(), writes(), "nobody knows what this session has written");
        }

        /// The quoted name of a role that may do nothing. All tests share it, and it stays.
        fn role(admin: &mut Client) -> String {
            let role = identifier("agentree test role");
            // Fails if it exists.
            let _ = admin.query(&format!("CREATE ROLE {role}"));
            role
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let mut admin = Client::connect(&self.target, "postgres").unwrap();
                for name in [&self.target.database, &snapshot_name(&self.target.database), &self.name] {
                    let _ = drop_with(&mut admin, name);
                }
            }
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn provide_copies_an_unused_database_with_its_settings() {
            let fixture = Fixture::new("agentree test free");
            assert_eq!(fixture.provide().unwrap(), Outcome::Copied);
            assert_eq!(fixture.count(), "2");
            let mut client = fixture.client(&fixture.name);
            assert_eq!(client.value("SHOW search_path").unwrap().unwrap(), "app, public");
            assert_eq!(client.value("SHOW app.motto").unwrap().unwrap(), "it's \\ fine");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_that_somebody_has_worked_with_is_never_replaced() {
            let fixture = Fixture::new("agentree test stays");
            fixture.provide().unwrap();
            fixture.client(&fixture.name).query("DELETE FROM public.t").unwrap();
            assert_eq!(fixture.provide().unwrap(), Outcome::Kept);
            assert_eq!(fixture.count(), "0");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_database_that_the_project_has_made_anew_is_not_replaced_and_goes_with_the_checkout() {
            let fixture = Fixture::new("agentree test anew");
            fixture.client("postgres").query(&format!("CREATE DATABASE {}", identifier(&fixture.name))).unwrap();
            assert_eq!(fixture.provide().unwrap(), Outcome::Own);
            fixture.discard().unwrap();
            assert_eq!(comment_of(&mut fixture.client("postgres"), &fixture.name).unwrap(), None);
        }

        /// Runs `next` while the server still makes the copy that a killed preparation has asked for.
        fn after_an_interruption(fixture: &Fixture, next: impl FnOnce()) {
            let (mut admin, draft) = (fixture.client("postgres"), draft_name(&fixture.name, "test"));
            std::thread::scope(|scope| {
                let making = scope.spawn(|| {
                    let (draft, source) = (identifier(&draft), identifier(&fixture.target.database));
                    let sql = format!("CREATE DATABASE {draft} TEMPLATE {source}");
                    fixture.client("postgres").query(&sql).unwrap();
                });
                while !is_being_made(&mut admin, &draft).unwrap() && !making.is_finished() {}
                next();
                making.join().unwrap();
            });
            assert_eq!(comment_of(&mut admin, &draft).unwrap(), None);
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_that_an_interrupted_preparation_has_asked_for_is_no_obstacle() {
            let fixture = Fixture::new("agentree test late");
            after_an_interruption(&fixture, || assert_eq!(fixture.provide().unwrap(), Outcome::Copied));
            assert_eq!(fixture.count(), "2");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_that_the_server_still_makes_is_deleted_as_well() {
            let fixture = Fixture::new("agentree test too late");
            after_an_interruption(&fixture, || fixture.discard().unwrap());
        }

        /// For example because another project has its server at this port at the moment.
        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_does_not_count_as_deleted_on_a_server_without_its_original() {
            let mut fixture = Fixture::new("agentree test elsewhere");
            fixture.discard().unwrap();
            let real = std::mem::replace(&mut fixture.target.database, "agentree test missing".into());
            let error = fixture.discard().unwrap_err().to_string();
            assert!(error.ends_with("has neither it nor agentree test missing, of which it is a copy"), "{error}");
            discard(&fixture.target, &fixture.name, None, owner()).unwrap();
            fixture.target.database = real;
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn provide_copies_a_database_in_use_without_ending_its_sessions() {
            let fixture = Fixture::new("agentree test busy");
            let mut user = fixture.client(&fixture.target.database);
            let outcome = fixture.provide().unwrap();
            assert_eq!(outcome, Outcome::FromSnapshot { age: Duration::ZERO });
            assert_eq!(fixture.count(), "2");
            assert_eq!(user.value("SELECT 1").unwrap().unwrap(), "1");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_has_what_was_written_a_moment_ago() {
            let fixture = Fixture::new("agentree test moment");
            let mut user = fixture.client(&fixture.target.database);
            fixture.provide().unwrap();
            fixture.discard().unwrap();
            // The server counts the rows of the second statement only when the session has rested for a while.
            for sql in ["SELECT n FROM public.t", "INSERT INTO public.t VALUES (3)"] {
                user.query(sql).unwrap();
            }
            fixture.provide().unwrap();
            assert_eq!(fixture.count(), "3");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_database_that_only_has_the_name_of_a_snapshot_is_left_alone() {
            let fixture = Fixture::new("agentree test own");
            let name = snapshot_name(&fixture.target.database);
            fixture.client("postgres").query(&format!("CREATE DATABASE {}", identifier(&name))).unwrap();
            fixture.client(&name).query("CREATE TABLE public.mine (n int)").unwrap();
            let _user = fixture.client(&fixture.target.database);
            let error = format!("{:#}", fixture.provide().unwrap_err());
            assert!(error.contains("there is a database agentree test own_agentree already"), "{error}");
            fixture.client(&name).query("SELECT n FROM public.mine").unwrap();
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_snapshot_follows_changes_of_the_schema() {
            let fixture = Fixture::new("agentree test schema");
            let mut user = fixture.client(&fixture.target.database);
            fixture.provide().unwrap();
            user.query("ALTER TABLE public.t ADD COLUMN extra int DEFAULT 7").unwrap();
            fixture.discard().unwrap();
            fixture.provide().unwrap();
            let extra = fixture.client(&fixture.name).value("SELECT extra FROM public.t LIMIT 1").unwrap();
            assert_eq!(extra.as_deref(), Some("7"));
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_database_of_another_repository_is_neither_used_nor_deleted() {
            let fixture = Fixture::new("agentree test foreign");
            fixture.provide().unwrap();
            let other = Owner { key: "other", ..owner() };
            let error = super::super::provide(&fixture.target, &fixture.name, other).unwrap_err().to_string();
            assert!(error.contains("there is a database agentree test foreign_1_3fa9 already"), "{error}");
            discard(&fixture.target, &fixture.name, None, other).unwrap_err();
            assert_eq!(fixture.count(), "2");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_role_that_may_not_make_databases_learns_what_helps() {
            for is_in_use in [false, true] {
                let fixture = Fixture::new("agentree test refused");
                let mut admin = fixture.client("postgres");
                let role = role(&mut admin);
                admin.query(&format!("ALTER ROLE {role} LOGIN PASSWORD 'pw'")).unwrap();
                let _user = is_in_use.then(|| fixture.client(&fixture.target.database));
                let user = "agentree test role".to_owned();
                let target = Postgres { user, password: Some("pw".into()), ..fixture.target.clone() };
                let error = super::super::provide(&target, &fixture.name, owner()).unwrap_err().to_string();
                assert!(error.ends_with("allow it with: ALTER ROLE \"agentree test role\" CREATEDB"), "{error}");
            }
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_belongs_to_the_role_that_the_original_belongs_to() {
            for is_in_use in [false, true] {
                let fixture = Fixture::new("agentree test owner");
                let mut admin = fixture.client("postgres");
                let role = role(&mut admin);
                let source = identifier(&fixture.target.database);
                admin.query(&format!("ALTER DATABASE {source} OWNER TO {role}")).unwrap();
                let _user = is_in_use.then(|| fixture.client(&fixture.target.database));
                fixture.provide().unwrap();
                let owner = "SELECT quote_ident(pg_get_userbyid(datdba)) FROM pg_database WHERE datname = ";
                let owner = admin.value(&format!("{owner}{}", literal(&fixture.name))).unwrap();
                assert_eq!(owner, Some(role), "in use: {is_in_use}");
            }
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_copy_has_the_rights_and_role_settings_of_the_original() {
            for is_in_use in [false, true] {
                let fixture = Fixture::new("agentree test rights");
                let source = identifier(&fixture.target.database);
                let mut admin = fixture.client("postgres");
                let role = role(&mut admin);
                admin.query(&format!("GRANT CREATE ON DATABASE {source} TO {role}")).unwrap();
                admin.query(&format!("REVOKE CONNECT ON DATABASE {source} FROM PUBLIC")).unwrap();
                admin.query(&format!("ALTER ROLE {role} IN DATABASE {source} SET search_path TO app, public")).unwrap();
                let _user = is_in_use.then(|| fixture.client(&fixture.target.database));
                fixture.provide().unwrap();
                let mut rights = |name: &str| {
                    let sql = "SELECT string_agg(item::text, ',' ORDER BY item::text) \
                               FROM pg_database, unnest(datacl) item WHERE datname = ";
                    admin.value(&format!("{sql}{}", literal(name))).unwrap().unwrap()
                };
                assert_eq!(rights(&fixture.name), rights(&fixture.target.database), "in use: {is_in_use}");
                let name = literal(&fixture.name);
                let settings = format!(
                    "SELECT setconfig FROM pg_db_role_setting JOIN pg_database d ON d.oid = setdatabase \
                     WHERE setrole <> 0 AND datname = {name}"
                );
                assert_eq!(admin.value(&settings).unwrap().as_deref(), Some("{\"search_path=app, public\"}"));
            }
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_role_learns_whose_databases_it_may_not_copy() {
            let mut fixture = Fixture::new("agentree test refusal");
            let (source, role) = (identifier(&fixture.target.database), "agentree_test_visitor");
            let mut admin = fixture.client("postgres");
            // Fails if it exists.
            let _ = admin.query(&format!("CREATE ROLE {role}"));
            admin.query(&format!("ALTER ROLE {role} LOGIN CREATEDB PASSWORD 'pw'")).unwrap();
            let visitor = Postgres { user: role.into(), password: Some("pw".into()), ..fixture.target.clone() };
            let administrator = std::mem::replace(&mut fixture.target, visitor);
            let error = fixture.provide().unwrap_err().to_string();
            assert!(error.ends_with("allow it with: GRANT \"postgres\" TO \"agentree_test_visitor\""), "{error}");
            // Not even its owner may make this setting for the copy.
            admin.query(&format!("ALTER DATABASE {source} OWNER TO {role}")).unwrap();
            admin.query(&format!("ALTER DATABASE {source} SET log_statement = 'all'")).unwrap();
            assert_eq!(fixture.provide().unwrap(), Outcome::Copied);
            fixture.target = administrator;
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_database_with_outdated_sort_orders_can_be_copied() {
            let fixture = Fixture::new("agentree test collation");
            let mut admin = fixture.client("postgres");
            if version(&mut admin).unwrap() < 150_000 {
                return;
            }
            let source = literal(&fixture.target.database);
            admin.query(&format!("UPDATE pg_database SET datcollversion = '0.1' WHERE datname = {source}")).unwrap();
            assert_eq!(fixture.provide().unwrap(), Outcome::Copied);
        }

        /// This only shows something on a server whose own databases use ICU.
        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_snapshot_of_a_database_without_icu_has_none_either() {
            let fixture = Fixture::new("agentree test libc");
            let mut admin = fixture.client("postgres");
            if version(&mut admin).unwrap() < 150_000 {
                return;
            }
            let source = identifier(&fixture.target.database);
            admin.query(&format!("DROP DATABASE {source}")).unwrap();
            admin.query(&format!("CREATE DATABASE {source} TEMPLATE template0 LOCALE_PROVIDER libc")).unwrap();
            let _user = fixture.client(&fixture.target.database);
            assert!(matches!(fixture.provide().unwrap(), Outcome::FromSnapshot { .. }));
            let provider = "SELECT datlocprovider FROM pg_database WHERE datname = ";
            let provider = admin.value(&format!("{provider}{}", literal(&fixture.name))).unwrap();
            assert_eq!(provider.as_deref(), Some("c"));
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_snapshot_sorts_like_the_original() {
            let fixture = Fixture::new("agentree test icu");
            let mut admin = fixture.client("postgres");
            if version(&mut admin).unwrap() < 150_000 {
                return;
            }
            let source = identifier(&fixture.target.database);
            admin.query(&format!("DROP DATABASE {source}")).unwrap();
            // In Swedish, ö comes last. The rule, which older versions do not know, puts b in front of a.
            let has_rules = version(&mut admin).unwrap() >= 160_000;
            let rules = if has_rules { "ICU_RULES '&[before 1]a<b'" } else { "" };
            let sql = "TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'sv-SE'";
            admin.query(&format!("CREATE DATABASE {source} {sql} {rules}")).unwrap();
            let _user = fixture.client(&fixture.target.database);
            assert!(matches!(fixture.provide().unwrap(), Outcome::FromSnapshot { .. }));
            let mut client = fixture.client(&fixture.name);
            let mut first =
                |of: &str| client.value(&format!("SELECT min(n) FROM (VALUES {of}) t(n)")).unwrap().unwrap();
            assert_eq!(first("('ö'), ('z')"), "z");
            assert_eq!(first("('a'), ('b')"), if has_rules { "b" } else { "a" });
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn provide_changes_nothing_behind_a_tunnel() {
            let fixture = Fixture::new("agentree test tunnel");
            let near = place::testing::tunnel("127.0.0.1:0", (&fixture.target.host, fixture.target.port));
            let target = Postgres { port: near.port(), ..fixture.target.clone() };
            let error = super::super::provide(&target, &fixture.name, owner()).unwrap_err().to_string();
            assert!(error.contains("may lead to another machine"), "{error}");
            assert_eq!(comment_of(&mut fixture.client("postgres"), &fixture.name).unwrap(), None);
        }

        #[test]
        #[cfg(unix)]
        #[ignore = "needs a Postgres server"]
        fn a_socket_can_lead_to_another_machine_as_well() {
            let fixture = Fixture::new("agentree test socket");
            let dir = tempfile::tempdir().unwrap();
            let far = (fixture.target.host.as_str(), fixture.target.port);
            // If the server is in a container that publishes this number, that is found, and is indeed on this machine.
            place::testing::tunnel_from_socket(&dir.path().join(".s.PGSQL.1"), far);
            let host = dir.path().to_str().unwrap().to_owned();
            let target = Postgres { host, port: 1, ..fixture.target.clone() };
            let error = super::super::provide(&target, &fixture.name, owner()).unwrap_err().to_string();
            assert!(error.contains(".s.PGSQL.1 may lead to another machine"), "{error}");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn discard_deletes_nothing_behind_a_tunnel() {
            let fixture = Fixture::new("agentree test far");
            fixture.provide().unwrap();
            let near = place::testing::tunnel("127.0.0.1:0", (&fixture.target.host, fixture.target.port));
            let target = Postgres { port: near.port(), ..fixture.target.clone() };
            let error = discard(&target, &fixture.name, None, owner()).unwrap_err().to_string();
            assert!(error.contains("may lead to another machine"), "{error}");
            assert_eq!(fixture.count(), "2");
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn a_port_that_the_user_trusts_may_lead_anywhere() {
            let fixture = Fixture::new("agentree test trusted");
            let near = place::testing::tunnel("127.0.0.1:0", (&fixture.target.host, fixture.target.port));
            let target = Postgres { port: near.port(), ..fixture.target.clone() };
            let owner = Owner { trusted_ports: &[near.port()], ..owner() };
            assert_eq!(super::super::provide(&target, &fixture.name, owner).unwrap(), Outcome::Copied);
            discard(&target, &fixture.name, None, owner).unwrap();
            assert_eq!(comment_of(&mut fixture.client("postgres"), &fixture.name).unwrap(), None);
        }

        #[test]
        #[ignore = "needs a Postgres server"]
        fn provide_says_when_there_is_no_original() {
            let mut fixture = Fixture::new("agentree test none");
            let real = std::mem::replace(&mut fixture.target.database, "agentree test missing".into());
            assert_eq!(fixture.provide().unwrap(), Outcome::NoOriginal);
            fixture.target.database = real;
        }
    }
}
