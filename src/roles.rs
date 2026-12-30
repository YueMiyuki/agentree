//! What the names of variables say about their values: `DB_HOST`, `DB_PORT` and `DB_NAME` are the address of one
//! database, and `DB_USER` is not its name even if it has the same value.

use crate::dotenv::{Variables, database_url, is_local};
use std::collections::{BTreeMap, BTreeSet};

pub const POSTGRES: &str = "Postgres";
pub const REDIS: &str = "Redis";
pub const SQLITE: &str = "SQLite";
/// One of which we do not know more.
pub const DATABASE: &str = "a database";

/// Services with data: the words by which schemes and variables mean them, and their usual ports.
const STORES: [(&str, &[&str], &[u16]); 19] = [
    (POSTGRES, &["postgres", "postgresql", "postgis", "pgsql", "pg", "psql", "npgsql", "ecto"], &[5432]),
    ("MySQL", &["mysql", "mysql2", "mariadb", "trilogy"], &[3306, 3307]),
    ("MongoDB", &["mongodb", "mongo"], &[27017]),
    (REDIS, &["redis", "rediss", "valkey", "valkeys"], &[6379, 6380]),
    ("RabbitMQ", &["amqp", "amqps", "rabbitmq"], &[5672]),
    ("ClickHouse", &["clickhouse"], &[8123]),
    ("SQL Server", &["sqlserver", "mssql"], &[1433]),
    ("NATS", &["nats"], &[4222]),
    ("Kafka", &["kafka"], &[9092]),
    ("Elasticsearch", &["elasticsearch", "elastic"], &[9200]),
    ("Meilisearch", &["meilisearch", "meili"], &[7700]),
    ("Cassandra", &["cassandra"], &[9042]),
    ("CockroachDB", &["cockroachdb", "cockroach"], &[26257]),
    ("CouchDB", &["couchdb"], &[5984]),
    // Projects often use its port for servers of their own.
    ("InfluxDB", &["influxdb", "influx"], &[]),
    ("Neo4j", &["neo4j", "bolt"], &[7687]),
    ("Qdrant", &["qdrant"], &[6333]),
    ("Turso", &["libsql"], &[]),
    (SQLITE, &["sqlite", "sqlite3"], &[]),
];

/// Services on the internet that keep the data of a project, by the end of their host names.
const HOSTED: [(&str, &str); 6] = [
    ("Supabase", ".supabase.co"),
    ("Convex", ".convex.cloud"),
    ("Firebase", ".firebaseio.com"),
    ("Turso", ".turso.io"),
    ("Upstash", ".upstash.io"),
    ("Neon", ".neon.tech"),
];

/// The service with data that a scheme, a variable or a setting such as `django.db.backends.mysql` means.
pub fn store_named(text: &str) -> Option<&'static str> {
    let text = text.to_ascii_lowercase();
    let kind = |word: &str| STORES.iter().find(|(_, words, _)| words.contains(&word)).map(|(kind, ..)| *kind);
    text.split(|c: char| !c.is_ascii_alphanumeric()).find_map(kind)
}

/// The service with data that usually has a port.
pub fn store_at(port: u16) -> Option<&'static str> {
    STORES.iter().find(|(.., ports)| ports.contains(&port)).map(|(kind, ..)| *kind)
}

/// Whether a host leads to this machine in the settings of a server that is no database.
pub fn is_here(host: &str) -> bool {
    host.is_empty() || is_local(host) || host.ends_with(".test") || host.ends_with(".local")
}

/// The host and the port in `https://user@host:1234/path`, `host:1234` or `host`. The host may also be the directory of
/// a Unix socket.
fn address(value: &str) -> (&str, Option<u16>) {
    let rest = value.split_once("://").map_or(value, |(_, rest)| rest);
    if rest.starts_with('/') {
        return (rest, None);
    }
    let authority = rest.split(['/', '?', '#', ',']).next().unwrap_or_default();
    let address = authority.rsplit_once('@').map_or(authority, |(_, address)| address);
    let (host, port) = match address.rsplit_once(':') {
        // More colons are those of an IPv6 address.
        Some((host, port)) if host.ends_with(']') || !host.contains(':') => (host, port.parse().ok()),
        _ => (address, None),
    };
    (host.trim_start_matches('[').trim_end_matches(']'), port)
}

/// What a variable says about a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Port,
    User,
    Password,
    /// The name of a database.
    Database,
    /// Which program the service is, for example `pgsql`.
    Kind,
    /// Everything in one, or at least where the service is.
    Url,
}

/// Whether a service with this name is a database.
fn is_database(service: &str) -> bool {
    let word = service.rsplit(['_', '.', '-']).next().unwrap_or_default();
    matches!(word, "DB" | "DATABASE") || store_named(word).is_some()
}

/// Splits the name of a variable into the name of a service and what the variable says about it: `SHOP_DB_HOST` is the
/// host of `SHOP_DB`, and `PORT` is the port of a service without a name.
pub fn role_of(variable: &str) -> Option<(String, Role)> {
    let upper = variable.to_ascii_uppercase();
    // `DB_NAME_TEST`, `DB_TEST_NAME` and `TEST_DB_NAME` say the same.
    let of_tests = format!("{upper}_").split_once("_TEST_").map(|(start, end)| format!("{start}_{end}"));
    if let Some((service, role)) = of_tests.and_then(|name| role_of(name.trim_end_matches('_'))) {
        return Some((format!("TEST_{service}").trim_end_matches('_').to_owned(), role));
    }
    // Postgres itself reads `PGHOST` and the like.
    let short = || Some(("PG", upper.strip_prefix("PG")?));
    let (service, word) = upper.rsplit_once(['_', '.', '-']).or_else(short).unwrap_or(("", &upper));
    let role = match word {
        "HOST" | "HOSTS" | "HOSTNAME" | "SERVER" | "SERVERS" | "ADDR" | "ADDRESS" | "BROKERS" => Role::Host,
        "PORT" => Role::Port,
        "USER" | "USERNAME" => Role::User,
        "PASSWORD" | "PASSWD" | "PASS" | "PWD" => Role::Password,
        "DATABASE" | "DB" | "DBNAME" => Role::Database,
        "NAME" if is_database(service) => Role::Database,
        "CONNECTION" | "DIALECT" | "TYPE" | "ENGINE" | "ADAPTER" | "CLIENT" | "DRIVER" => Role::Kind,
        "URL" | "URI" | "DSN" | "ENDPOINT" | "ACCOUNT" => Role::Url,
        _ => return None,
    };
    // `POSTGRES_DB_HOST` and `POSTGRES_HOST` say the same.
    let short = service.strip_suffix("_DB").filter(|rest| store_named(rest).is_some());
    Some((short.unwrap_or(service).to_owned(), role))
}

/// What all variables whose names begin alike say about a service. What they do not say is empty.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Service<'a> {
    /// The beginning of the names, in capitals.
    pub name: String,
    variables: Vec<&'a str>,
    pub host: &'a str,
    pub port: Option<u16>,
    pub user: &'a str,
    pub password: Option<&'a str>,
    /// The name of a database.
    pub database: &'a str,
    kind: &'a str,
    /// Whether the address is that of another database with a similar name, because the variables have none.
    pub is_guess: bool,
    /// Whether it is on another machine, or known by its name only among containers.
    pub is_elsewhere: bool,
}

impl<'a> Service<'a> {
    /// Whether it is a database. A server of the project can also have a variable with the name of the database that it
    /// uses, but none with the login.
    pub fn is_database(&self) -> bool {
        is_database(&self.name) || self.is_guess || !(self.database.is_empty() || self.user.is_empty())
    }

    /// Whether the variables are for logging into a server.
    pub fn has_login(&self) -> bool {
        !(self.host.is_empty() || self.user.is_empty()) && self.password.is_some()
    }

    /// Which program it is, if that is clear.
    pub fn store(&self) -> Option<&'static str> {
        let by_user = || (self.user == "postgres").then_some(POSTGRES);
        store_named(self.kind).or_else(|| store_named(&self.name)).or_else(|| store_at(self.port?)).or_else(by_user)
    }

    /// The variable that says something about it.
    pub fn variable(&self, role: Role) -> Option<&'a str> {
        self.variables.iter().copied().find(|name| role_of(name).is_some_and(|(_, of)| of == role))
    }

    /// The port if the variables say nothing else that leads to a server on this machine. It can be the one at which a
    /// container publishes it.
    pub fn lone_port(&self) -> Option<u16> {
        self.port.filter(|_| self.host.is_empty() && (self.database.is_empty() || self.is_elsewhere))
    }

    /// Whether the variables say where the database is.
    pub fn has_address(&self) -> bool {
        self.is_database() && (!self.host.is_empty() || self.port.is_some())
    }

    /// The port of the server if it is one of Postgres. Without an address, the variables may be those of an image for
    /// containers, but programs that read `PGDATABASE` look for the server on this machine then.
    pub fn postgres_port(&self) -> Option<u16> {
        (self.has_address() || self.name == "PG").then(|| self.port.unwrap_or(5432))
    }
}

/// All services that a set of variables describes.
#[derive(Debug, Default)]
pub struct Services<'a>(BTreeMap<String, Service<'a>>);

impl<'a> Services<'a> {
    pub fn of(variables: &'a Variables) -> Self {
        let mut found: BTreeMap<String, Service> = BTreeMap::new();
        for (variable, value) in variables.iter().filter(|(_, value)| !value.is_empty()) {
            let Some((name, role)) = role_of(variable) else { continue };
            // `HOST` and `PORT` alone are those of the project's own server, and a URL needs no other variables.
            if role == Role::Url || name.is_empty() && role != Role::Database {
                continue;
            }
            let service = found.entry(name.clone()).or_insert_with(|| Service { name, ..Service::default() });
            service.variables.push(variable);
            match role {
                Role::Host if service.host.is_empty() => {
                    let (host, port) = address(value);
                    (service.host, service.port) = (host, service.port.or(port));
                }
                Role::Port => service.port = value.parse().ok().or(service.port),
                Role::User if service.user.is_empty() => service.user = value,
                Role::Password => service.password = service.password.or(Some(value)),
                Role::Database if service.database.is_empty() => service.database = value,
                Role::Kind => service.kind = value,
                _ => {}
            }
        }
        let mut all = Self(found);
        all.follow_urls(variables);
        all.complete_addresses();
        all.find_those_elsewhere(variables);
        all
    }

    /// Finds those that are not on this machine because their URL leads elsewhere.
    fn follow_urls(&mut self, variables: &Variables) {
        for (variable, value) in variables {
            let Some((name, Role::Url)) = role_of(variable) else { continue };
            let Some(service) = self.0.get_mut(&name) else { continue };
            // `APP_URL=https://shop.example.net` is a page of the project, and not the server of its database.
            let is_page = value.starts_with("http")
                && variable.to_ascii_uppercase().ends_with("URL")
                && !(name.contains("DB") || is_database(&name));
            let host = host_in_pairs(value, usual_host(variables)).unwrap_or(address(value).0);
            service.is_elsewhere |= !is_page && !is_here(host);
        }
    }

    /// Gives a database without an address that of a similar one: `TEST_DB_NAME` is on the server of `DB_HOST` if nobody
    /// says otherwise.
    fn complete_addresses(&mut self) {
        let known: Vec<Service> = self.iter().filter(|service| service.has_address()).cloned().collect();
        let is_without = |service: &&mut Service| service.host.is_empty() && service.port.is_none();
        let is_named = |service: &&mut Service| !(service.database.is_empty() || service.is_elsewhere);
        for service in self.0.values_mut().filter(is_without).filter(is_named) {
            let is_similar = |other: &&Service| {
                service.name.ends_with(&format!("_{}", other.name))
                    || service.name == "TEST" && !other.database.is_empty()
            };
            if let Some(Service { host, port, user, password, kind, .. }) = known.iter().find(is_similar) {
                (service.host, service.port, service.kind, service.is_guess) = (host, *port, kind, true);
                if service.user.is_empty() {
                    (service.user, service.password) = (user, *password);
                }
            }
        }
    }

    /// Finds the others that are not on this machine. If the variables of a service name no host, the address of a database
    /// with the same name can do that.
    fn find_those_elsewhere(&mut self, variables: &Variables) {
        let in_urls = variables.values().filter_map(|value| database_url(value));
        let in_urls = in_urls.map(|(found, _)| (found.host, found.database));
        let named = self.iter().map(|service| (service.host.to_owned(), service.database.to_owned()));
        let is_away = |(host, name): &(String, String)| !(name.is_empty() || host.is_empty() || is_local(host));
        let databases: BTreeSet<(String, String)> = in_urls.chain(named).filter(is_away).collect();
        for service in self.0.values_mut() {
            // Containers know each other by names without dots. A port without a host is the one at which such a server
            // can be reached from outside.
            let is_meant = |(host, name): &(String, String)| {
                name == service.database && (service.port.is_none() || !host.contains('.'))
            };
            service.is_elsewhere = match service.host {
                // Programs that read `PGDATABASE` look for the server on this machine.
                "" if service.name == "PG" => false,
                "" => service.is_elsewhere || databases.iter().any(is_meant),
                host if service.is_database() => !is_local(host),
                host => !is_here(host),
            };
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Service<'a>> {
        self.0.values()
    }

    /// The service that a variable belongs to.
    pub fn with(&self, variable: &str) -> Option<&Service<'a>> {
        self.0.get(&role_of(variable)?.0)
    }
}

/// A service with data that a variable leads to.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Store<'a> {
    pub variable: &'a str,
    /// Which program it is.
    pub kind: &'static str,
    pub host: &'a str,
}

/// Where programs of Postgres look for the server if nobody says it.
fn usual_host(variables: &Variables) -> &str {
    variables.get("PGHOST").filter(|host| !host.is_empty()).map_or("localhost", String::as_str)
}

/// The host in a connection string such as `host=localhost dbname=shop` or `Data Source=localhost;Initial Catalog=shop`.
/// If one of Postgres names none, it is the `usual` one.
pub fn host_in_pairs<'a>(value: &'a str, usual: &'a str) -> Option<&'a str> {
    let find = |names: &[&str]| {
        let pairs = value.split([' ', ';']).filter_map(|pair| pair.split_once('='));
        // In PHP, the driver comes first: `mysql:host=localhost;dbname=shop`.
        let mut pairs = pairs.map(|(name, value)| (name.rsplit_once(':').map_or(name, |(_, name)| name), value));
        pairs.find(|(name, _)| names.iter().any(|known| name.eq_ignore_ascii_case(known))).map(|(_, value)| value)
    };
    find(&["dbname", "database", "catalog"])?;
    let host = find(&["host", "hostaddr", "server", "source"]).or_else(|| find(&["dbname"]).map(|_| usual))?;
    // SQL Server also calls this machine `.`, `(local)` and `(localdb)\v11.0`.
    Some(if host.starts_with(['.', '(']) { "localhost" } else { address(host).0 })
}

/// The services with data that a new checkout has in common with the main one. `before` are the variables of a file in
/// the main checkout, and `after` those in the new one.
pub fn shared_stores<'a>(before: &'a Variables, after: &Variables) -> Vec<Store<'a>> {
    let is_same = |variable: &str| before.get(variable) == after.get(variable);
    let mut found = Vec::new();
    for (variable, value) in before.iter().filter(|(variable, _)| is_same(variable)) {
        let Some((scheme, _)) = value.split_once("://") else {
            found.extend(host_in_pairs(value, usual_host(before)).map(|host| Store { variable, kind: DATABASE, host }));
            continue;
        };
        let (host, port) = address(value);
        let by_host = || HOSTED.iter().find(|(_, end)| host.ends_with(end)).map(|(kind, _)| *kind);
        let by_name = || {
            let (service, _) = role_of(variable).filter(|(_, role)| *role == Role::Url)?;
            store_named(service.rsplit('_').next()?)
        };
        let by_port = || store_at(port.filter(|_| scheme.starts_with("http"))?);
        let kind = store_named(scheme).or_else(by_host).or_else(by_name).or_else(by_port);
        let kind = kind.filter(|kind| *kind != SQLITE);
        found.extend(kind.map(|kind| Store { variable, kind, host }));
    }
    // Nothing says where such a server is.
    let is_lost = |service: &Service| service.is_elsewhere && service.host.is_empty();
    for service in Services::of(before).0.into_values().filter(|service| !is_lost(service)) {
        let kind = service.store().or_else(|| service.is_database().then_some(DATABASE));
        let roles = if service.is_guess { [Role::Database; 2] } else { [Role::Host, Role::Port] };
        let variable = roles.into_iter().find_map(|role| service.variable(role));
        if let (Some(kind), Some(variable)) = (kind, variable)
            && kind != SQLITE
            && service.variables.iter().all(|variable| is_same(variable))
        {
            let host = if service.host.is_empty() { "localhost" } else { service.host };
            found.push(Store { variable, kind, host });
        }
    }
    found.retain(|store| is_reachable(store.host));
    found
}

/// The hosts to which variables lead.
pub fn hosts(variables: &Variables) -> impl Iterator<Item = &str> {
    variables.iter().filter_map(|(name, value)| {
        let is_address = value.contains("://") || role_of(name).is_some_and(|(_, role)| role == Role::Host);
        host_in_pairs(value, usual_host(variables)).or_else(|| is_address.then(|| address(value).0))
    })
}

/// Whether a program on this machine reaches a host by this name. Others mean something only among containers, or are
/// yet to be replaced.
fn is_reachable(host: &str) -> bool {
    let is_example = host.ends_with("example.com") || host.contains("your-");
    is_local(host) || (host.contains('.') && !host.contains(['$', '<', '{']) && !is_example)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variables(list: &[(&str, &str)]) -> Variables {
        list.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    /// The services with data in a file that is the same in both checkouts.
    fn shared(list: &[(&str, &str)]) -> Vec<String> {
        let variables = variables(list);
        // The variable of a host can also have the address of a website.
        let found: BTreeSet<Store> = shared_stores(&variables, &variables).into_iter().collect();
        found.iter().map(|store| format!("{}: {} on {}", store.variable, store.kind, store.host)).collect()
    }

    #[test]
    fn the_last_word_of_a_name_states_the_role() {
        let role = |name: &str| role_of(name).map(|(service, role)| format!("{service} {role:?}")).unwrap_or_default();
        assert_eq!(role("DB_HOST"), "DB Host");
        assert_eq!(role("shop.db.username"), "SHOP.DB User");
        assert_eq!(role("PGDATABASE"), "PG Database");
        assert_eq!(role("PORT"), " Port");
        assert_eq!((role("DB_NAME"), role("APP_NAME")), ("DB Database".into(), String::new()));
        assert_eq!(
            (role("POSTGRES_DB"), role("POSTGRES_DB_NAME")),
            ("POSTGRES Database".into(), "POSTGRES Database".into())
        );
        assert_eq!(role("DB_SCHEMA"), "");
        let of_tests = ["DB_NAME_TEST", "DB_TEST_NAME", "TEST_DB_NAME", "DB_TEST_DATABASE"];
        assert_eq!(of_tests.map(role), ["TEST_DB Database"; 4]);
        assert_eq!(["TEST_DB", "DB_TEST", "TEST_PORT"].map(role), ["TEST Database", "TEST Database", "TEST Port"]);
        assert_eq!(
            (role("POSTGRES_TEST_DB"), role("JWT_TEST_SECRET")),
            ("TEST_POSTGRES Database".into(), String::new())
        );
    }

    #[test]
    fn a_host_can_be_given_in_several_forms() {
        assert_eq!(address("localhost"), ("localhost", None));
        assert_eq!(address("localhost:3307"), ("localhost", Some(3307)));
        assert_eq!(address("https://me:pw@api.example.net:8443/v1"), ("api.example.net", Some(8443)));
        assert_eq!((address("[::1]:5432"), address("::1")), (("::1", Some(5432)), ("::1", None)));
        assert_eq!(address("/var/run/postgresql"), ("/var/run/postgresql", None));
    }

    #[test]
    fn services_with_data_are_recognised_by_their_urls() {
        let found = |value: &str| shared(&[("X", value)]).pop().unwrap_or_default();
        assert_eq!(found("mysql://root:pw@localhost:3306/shop"), "X: MySQL on localhost");
        assert_eq!(
            found("mongodb+srv://u:p@cluster0.ab12.mongodb.net/shop?w=1"),
            "X: MongoDB on cluster0.ab12.mongodb.net"
        );
        assert_eq!(found("postgresql+asyncpg://u:p@ep-x.neon.tech/db"), "X: Postgres on ep-x.neon.tech");
        assert_eq!(found("https://abc.supabase.co"), "X: Supabase on abc.supabase.co");
        assert_eq!(found("cockroachdb://root@localhost:26257/shop"), "X: CockroachDB on localhost");
        assert_eq!(found("bolt://localhost:7687"), "X: Neo4j on localhost");
        // The port says what a website does not.
        assert_eq!(found("http://localhost:7700"), "X: Meilisearch on localhost");
        assert_eq!(found("http://localhost:9200/shop"), "X: Elasticsearch on localhost");
        for other in [
            "http://localhost:3000",
            // Mail for tests and traces.
            "http://localhost:8025",
            "http://localhost:4318",
            "mysql://db:3306/shop",
            "https://api.stripe.com",
            "postgres://user@$HOST/db",
            "3000",
            "redis://your-host.example.com",
        ] {
            assert_eq!(found(other), "", "{other}");
        }
    }

    #[test]
    fn services_with_data_are_recognised_by_the_names_of_variables() {
        assert_eq!(shared(&[("REDIS_ADDR", "localhost:6379")]), ["REDIS_ADDR: Redis on localhost"]);
        assert_eq!(
            shared(&[("KAFKA_BROKERS", "localhost:9092,localhost:9093")]),
            ["KAFKA_BROKERS: Kafka on localhost"]
        );
        assert_eq!(
            shared(&[("ELASTICSEARCH_HOST", "http://localhost:9200")]),
            ["ELASTICSEARCH_HOST: Elasticsearch on localhost"]
        );
        assert_eq!(shared(&[("CASSANDRA_HOSTS", "127.0.0.1")]), ["CASSANDRA_HOSTS: Cassandra on 127.0.0.1"]);
        for (name, port, kind) in
            [("COUCHDB", 5984, "CouchDB"), ("INFLUX", 8086, "InfluxDB"), ("QDRANT", 6333, "Qdrant")]
        {
            let (variable, url) = (format!("{name}_URL"), format!("http://localhost:{port}"));
            assert_eq!(shared(&[(&variable, &url)]), [format!("{variable}: {kind} on localhost")]);
        }
        assert_eq!(shared(&[("DB_HOST", "127.0.0.1"), ("DB_CONNECTION", "mysql")]), ["DB_HOST: MySQL on 127.0.0.1"]);
        assert_eq!(shared(&[("DB_PORT", "3310"), ("DB_NAME", "shop")]), ["DB_PORT: a database on localhost"]);
        assert_eq!(
            shared(&[("X_HOST", "localhost"), ("X_USER", "me"), ("X_DATABASE", "shop")]),
            ["X_HOST: a database on localhost"]
        );
        assert_eq!(shared(&[("ORDERS_PORT", "4000"), ("ORDERS_DB", "orders")]), [""; 0]);
        for other in [("REDIS_HOST", "redis"), ("API_HOST", "localhost"), ("LISTEN_ADDR", ":8080")] {
            assert_eq!(shared(&[other]), [""; 0], "{other:?}");
        }
        assert_eq!(shared(&[("DB_HOST", "127.0.0.1"), ("DB_CONNECTION", "sqlite")]), [""; 0]);
    }

    #[test]
    fn services_with_data_are_recognised_in_connection_strings() {
        assert_eq!(shared(&[("DSN", "host=localhost user=me dbname=shop")]), ["DSN: a database on localhost"]);
        assert_eq!(shared(&[("Default", "Server=127.0.0.1,1433;Database=shop")]), ["Default: a database on 127.0.0.1"]);
        assert_eq!(shared(&[("X", "Data Source=(local);Initial Catalog=shop")]), ["X: a database on localhost"]);
        assert_eq!(
            shared(&[("ELASTICSEARCH_URL", "http://localhost:9200")]),
            ["ELASTICSEARCH_URL: Elasticsearch on localhost"]
        );
        // Programs of Postgres look for the server on this machine, unless a variable names another one.
        let without = ("DSN", "user=me dbname=shop sslmode=disable");
        assert_eq!(shared(&[without]), ["DSN: a database on localhost"]);
        assert_eq!(shared(&[without, ("PGHOST", "db.example.net")])[0], "DSN: a database on db.example.net");
        assert_eq!(shared(&[without, ("PGHOST", "db")]), [""; 0]);
        for there in ["mysql:host=db.example.net;dbname=shop", "hostaddr=192.0.2.1 dbname=shop"] {
            assert!(!shared(&[("DSN", there)]).concat().contains("localhost"), "{there}");
        }
        for other in [
            ("DSN", "host=db dbname=shop"),
            ("X", "host=localhost"),
            ("REDIS_COMMANDER_URL", "http://localhost:8081"),
            ("DATABASE_URL", "sqlite:///./shop.db"),
        ] {
            assert_eq!(shared(&[other]), [""; 0], "{other:?}");
        }
    }

    #[test]
    fn a_service_with_another_database_in_the_checkout_is_not_shared() {
        let before =
            variables(&[("DB_HOST", "localhost"), ("DB_NAME", "shop"), ("MONGO_URL", "mongodb://localhost/shop")]);
        let after =
            variables(&[("DB_HOST", "localhost"), ("DB_NAME", "shop_1"), ("MONGO_URL", "mongodb://localhost/shop")]);
        let shared = shared_stores(&before, &after);
        assert_eq!(shared, [Store { variable: "MONGO_URL", kind: "MongoDB", host: "localhost" }]);
    }
}
