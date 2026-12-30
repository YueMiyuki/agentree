//! What a Compose project claims on this machine, and what a checkout needs instead.

use super::{PROJECT, StandIns, digest};
use crate::dotenv::{self, Changes};
use crate::env::read;
use crate::path::file_name;
use crate::roles::store_at;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Takes back what the files before have set.
const RESET: &str = "!reset null";

/// Parts of the paths at which servers in containers keep their data.
const DATA: [&str; 5] = ["/var/lib/", "/var/opt/", "bitnami", "data", "storage"];

/// The parts of `docker compose config` that can be the same in all checkouts.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    /// Why it lacks the services that nobody starts by default.
    pub(super) failure: Option<String>,
    /// Whether Compose cannot read the file without others.
    pub(super) is_part: bool,
    services: BTreeMap<String, Service>,
    volumes: BTreeMap<String, Volume>,
    networks: BTreeMap<String, Network>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Service {
    container_name: Option<String>,
    image: Option<String>,
    build: Option<Build>,
    network_mode: Option<String>,
    networks: BTreeMap<String, Option<Address>>,
    /// Only what may be a port. Other values may be secret.
    environment: BTreeMap<String, Option<String>>,
    /// Files with more variables, if Compose has not read them.
    env_file: Vec<EnvFile>,
    ports: Vec<Port>,
    /// Without directories in the checkout.
    volumes: Vec<Mount>,
    working_dir: Option<String>,
    /// Whether it runs a program of the project itself. All others run an image as it is.
    is_own: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EnvFile {
    path: PathBuf,
}

/// Tells that an image is built. How that is done does not matter and may be secret.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Build {}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Address {
    ipv4_address: Option<String>,
    ipv6_address: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Port {
    host_ip: Option<String>,
    /// On this machine. May be a range of ports. Missing if Docker chooses one.
    published: Option<String>,
    /// In the container.
    target: u16,
    /// What a variable that sets the port in the container looks like in a Compose file.
    expression: Option<String>,
    protocol: Option<String>,
    /// Whether the Compose file itself says which port of this machine it is, and not a variable.
    is_literal: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Mount {
    #[serde(rename = "type")]
    kind: String,
    source: Option<String>,
    target: String,
    read_only: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Volume {
    name: Option<String>,
    external: bool,
    driver_opts: DriverOptions,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct DriverOptions {
    /// Where the data is. Missing if Docker chooses the place, or if it is in the checkout.
    device: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Network {
    name: Option<String>,
    external: bool,
    ipam: Addresses,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Addresses {
    config: Vec<Value>,
}

/// Whether something has the same name in every checkout.
fn is_fixed(name: &str) -> bool {
    !name.contains(PROJECT)
}

impl Service {
    /// Variables that hold a port of the container which the project has fixed, with the value from the main checkout.
    /// An environment file has another one here, and the server would listen where nobody expects it.
    fn fixed_ports(&self) -> BTreeMap<&str, &str> {
        let fixed = self.ports.iter().filter(|port| port.expression.is_none()).map(|port| port.target.to_string());
        let fixed: BTreeSet<String> = fixed.collect();
        let variables = self.environment.iter().filter_map(|(name, value)| Some((&**name, value.as_deref()?)));
        let found: BTreeMap<&str, &str> = variables.filter(|(_, value)| fixed.contains(*value)).collect();
        match found.get_key_value("PORT") {
            // The others may be for addresses that people open on this machine.
            Some((name, value)) => BTreeMap::from([(*name, *value)]),
            None => found,
        }
    }

    fn writes_to(&self, volume: &String) -> bool {
        self.volumes.iter().any(|mount| !mount.read_only && mount.source.as_ref() == Some(volume))
    }
}

impl Port {
    /// The entry for a Compose file, with another port of this machine.
    fn entry(&self, port: &mut impl FnMut(u16) -> Option<u16>) -> String {
        let address = match &self.host_ip {
            Some(address) if address.contains(':') => format!("[{address}]:"),
            Some(address) => format!("{address}:"),
            None => String::new(),
        };
        let published = self.published.as_ref().and_then(|published| match published.parse() {
            Ok(old) => port(old).map(|new| new.to_string()),
            // Docker takes a port of the range that is free.
            Err(_) => Some(published.clone()),
        });
        let published = match published {
            None if address.is_empty() => String::new(),
            published => format!("{}:", published.unwrap_or_default()),
        };
        // Compose fills in the variable, so this is the port on which the server in the container listens.
        let target = self.expression.clone().unwrap_or_else(|| self.target.to_string());
        format!("{address}{published}{target}/{}", self.protocol.as_deref().unwrap_or("tcp"))
    }
}

impl Mount {
    /// The directory outside of the checkout in which a server keeps its data.
    fn shared_data(&self) -> Option<&String> {
        let is_data = self.kind == "bind" && !self.read_only && DATA.iter().any(|part| self.target.contains(part));
        self.source.as_ref().filter(|source| is_data && !Path::new(source).is_file())
    }
}

/// New names for the volumes, networks and images that the projects of a repository make. The kind and the name in the
/// main checkout lead to each.
pub type Names = BTreeMap<(&'static str, String), String>;

/// What has to be different in a checkout.
#[derive(Debug, Default)]
pub struct Separation {
    /// Parts of a Compose file.
    parts: Map<String, Value>,
    /// What people should know about it, and what cannot be different.
    pub notes: Vec<String>,
}

impl Separation {
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Whether the project would use data of the main checkout without this.
    pub fn has_volumes(&self) -> bool {
        self.parts.contains_key("volumes")
    }

    /// The text of the Compose file that gives the project its name.
    pub(super) fn file_for(&self, project: &str) -> String {
        let mut file = Map::from_iter([("name".to_owned(), json!(project))]);
        file.extend(self.parts.clone());
        // JSON is YAML, too, but Compose wants its tags without quotes.
        let text = format!("{:#}\n", Value::Object(file)).replace(&format!("\"{RESET}\""), RESET);
        text.replace("\"ports\": [", "\"ports\": !override [")
    }
}

/// Leaves out what is empty.
fn without_empty(map: Map<String, Value>) -> Map<String, Value> {
    let filled = map.into_iter().map(|(key, value)| match value {
        Value::Object(map) => (key, without_empty(map).into()),
        other => (key, other),
    });
    let is_empty = |value: &Value| match value {
        Value::Null => true,
        Value::Array(list) => list.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    };
    filled.filter(|(_, value)| !is_empty(value)).collect()
}

impl Model {
    /// Makes an answer of Compose independent of the checkout `top` in which we have asked, and leaves out what may be
    /// secret. The Compose files are in the directory `dir`.
    pub(super) fn generalize(&mut self, top: &Path, dir: &Path, stand_ins: &StandIns, undo: &Changes) {
        let is_inside = |path: &str| Path::new(path).starts_with(top);
        let of_main = |port: u16| match stand_ins.get(&port) {
            Some((_, of_main)) => of_main.unwrap_or(port),
            // Compose has read environment files of the checkout.
            None => undo.ports.get(&port).copied().unwrap_or(port),
        };
        let restore = |name: &mut Option<String>| {
            let known = stand_ins.iter().filter_map(|(number, (_, of_main))| Some((number, (*of_main)?)));
            for (number, port) in known {
                *name = name.take().map(|name| name.replace(&number.to_string(), &port.to_string()));
            }
        };
        for service in self.services.values_mut() {
            restore(&mut service.container_name);
            restore(&mut service.image);
            for port in &mut service.ports {
                port.expression = stand_ins.get(&port.target).map(|(name, of_main)| match of_main {
                    Some(of_main) => format!("${{{name}:-{of_main}}}"),
                    None => format!("${{{name}}}"),
                });
                port.target = of_main(port.target);
                let published = port.published.as_ref().and_then(|published| published.parse().ok());
                port.is_literal = published.is_some_and(|port| of_main(port) == port && !stand_ins.contains_key(&port));
                port.published = published.map(|port| of_main(port).to_string()).or(port.published.take());
            }
            for file in std::mem::take(&mut service.env_file).iter().rev() {
                for (name, value) in read(&file.path).map(|text| dotenv::variables(&text)).unwrap_or_default() {
                    service.environment.entry(name).or_insert(Some(value));
                }
            }
            service.environment.retain(|_, value| {
                let port = value.as_ref().and_then(|value| value.parse().ok());
                *value = port.map(|port| of_main(port).to_string());
                value.is_some()
            });
            // With the directory of the project in it, even a web server from an image shows the project's own pages.
            let has_project = |mount: &Mount| mount.source.as_ref().is_some_and(|source| dir.starts_with(source));
            let has_sources = service.working_dir.take().is_some() || service.volumes.iter().any(has_project);
            service.is_own = service.build.is_some() || has_sources;
            let is_shared = |mount: &Mount| !mount.source.as_ref().is_some_and(|source| is_inside(source));
            service.volumes.retain(|mount| mount.kind == "volume" || is_shared(mount));
        }
        self.networks.values_mut().for_each(|network| restore(&mut network.name));
        for volume in self.volumes.values_mut() {
            restore(&mut volume.name);
            volume.driver_opts.device.take_if(|device| is_inside(device) || !device.contains(['/', '\\']));
        }
    }

    /// Volumes that the project makes under a name that is the same in every checkout: what the project calls each, and
    /// the name.
    pub fn fixed_volumes(&self) -> impl Iterator<Item = (&str, &str)> {
        let own = self.volumes.iter().filter(|(_, volume)| !volume.external);
        own.filter_map(|(key, volume)| Some((&**key, volume.name.as_deref().filter(|name| is_fixed(name))?)))
    }

    /// Whether anything but the names of its volumes is the same in every checkout.
    pub fn is_tied(&self) -> bool {
        let is_fixed = |name: &Option<String>| name.as_deref().is_some_and(is_fixed);
        let is_tied = |service: &Service| {
            is_fixed(&service.container_name)
                || service.ports.iter().any(|port| port.is_literal)
                || service.volumes.iter().any(|mount| mount.shared_data().is_some())
        };
        self.services.values().any(is_tied)
            || self.networks.values().any(|network| is_fixed(&network.name))
            || self.volumes.values().any(|volume| volume.external || volume.driver_opts.device.is_some())
    }

    /// Whether none of the services runs a program of the project itself.
    pub fn is_foreign(&self) -> bool {
        !self.services.values().any(|service| service.is_own)
    }

    /// Ports of this machine that lead to programs of others, each with the names of the program among containers and the
    /// port in the container. A file that is only a part of a project need not say what a service runs.
    pub fn foreign_ports(&self) -> impl Iterator<Item = ([&str; 2], u16, u16)> {
        let foreign = self.services.iter().filter(|(_, service)| !service.is_own && service.image.is_some());
        let ports = foreign.flat_map(|(name, service)| {
            let names = [name, service.container_name.as_ref().unwrap_or(name)].map(String::as_str);
            service.ports.iter().map(move |port| (names, port))
        });
        ports.filter_map(|(names, port)| Some((names, port.published.as_ref()?.parse().ok()?, port.target)))
    }

    /// Ports of this machine that lead to programs of the project itself. A server with data is none of these, even if the
    /// project builds its image.
    pub fn own_ports(&self) -> impl Iterator<Item = u16> {
        let own = self.services.values().filter(|service| service.is_own);
        let ports = own.flat_map(|service| &service.ports).filter(|port| store_at(port.target).is_none());
        ports.filter_map(|port| port.published.as_ref()?.parse().ok())
    }

    /// The name of the service that is reached by a port of this machine.
    pub fn publisher(&self, port: u16) -> Option<&str> {
        let port = Some(port.to_string());
        let publishes = |service: &Service| service.ports.iter().any(|known| known.published == port);
        self.services.iter().find(|(_, service)| publishes(service)).map(|(name, _)| name.as_str())
    }

    /// New names for what the project makes. It is called `project` here, and `main` in the main checkout if anybody can
    /// tell.
    pub fn names(&self, project: &str, main: Option<&str>) -> Names {
        let volumes = self.volumes.iter().filter(|(_, volume)| !volume.external);
        let volumes = volumes.map(|(key, volume)| ("volumes", key, &volume.name));
        let networks = self.networks.iter().filter(|(_, network)| !network.external);
        let networks = networks.map(|(key, network)| ("networks", key, &network.name));
        let made = volumes.chain(networks).filter_map(|(kind, key, name)| {
            let name = name.as_ref()?;
            let is_fixed = is_fixed(name);
            let new = if is_fixed { format!("{project}_{key}") } else { name.replace(PROJECT, project) };
            Some(((kind, if is_fixed { name.clone() } else { name.replace(PROJECT, main?) }), new))
        });
        let built = self.services.iter().filter(|(_, service)| service.build.is_some());
        let images = built.filter_map(|(key, service)| {
            let image = service.image.as_ref().filter(|image| is_fixed(image))?;
            Some((("images", image.clone()), format!("{project}-{key}").to_lowercase()))
        });
        made.chain(images).collect()
    }

    /// What a checkout needs so that the project does not touch anything of others. `names` are those of all projects of
    /// the repository, because one can use what another one makes. `port` returns the new port for a published one; if
    /// there is none, Docker chooses.
    pub fn separate(&self, project: &str, names: &Names, mut port: impl FnMut(u16) -> Option<u16>) -> Separation {
        let (mut services, mut volumes, mut networks) = (Map::new(), Map::new(), Map::new());
        let (mut notes, mut replaced) = (Vec::new(), Vec::new());
        let new_name = |kind: &'static str, name: &Option<String>| names.get(&(kind, name.clone()?));
        let is_of_others = |network: &Network| network.external && new_name("networks", &network.name).is_none();
        for (name, service) in &self.services {
            let old_name = service.container_name.as_ref().filter(|name| is_fixed(name));
            // Other services may connect to it by that name.
            let is_own = |key: &&String| self.networks.get(*key).is_some_and(|network| !is_of_others(network));
            let alias = |key: &String| Some((key.clone(), json!({ "aliases": [old_name?] })));
            let mut mounts = Vec::new();
            for (mount, source) in service.volumes.iter().filter_map(|mount| Some((mount, mount.shared_data()?))) {
                let mut key = format!("{}-{}", file_name(Path::new(source)), &digest(source)[..8]);
                key.retain(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
                mounts.push(json!({ "type": "volume", "source": key, "target": mount.target }));
                volumes.insert(key.clone(), json!({ "name": format!("{project}_{key}") }));
                replaced.push(format!("{source} (for {name})"));
            }
            let is_published = service.ports.iter().any(|port| port.published.is_some());
            let ports = service.ports.iter().filter(|_| is_published).map(|known| known.entry(&mut port));
            let entry = json!({
                "container_name": old_name.map(|_| RESET),
                "networks": service.networks.keys().filter(is_own).filter_map(alias).collect::<Map<_, _>>(),
                "image": new_name("images", &service.image),
                "ports": ports.collect::<Vec<_>>(),
                "environment": service.fixed_ports(),
                "volumes": mounts,
            });
            services.insert(name.clone(), entry);
        }

        for (key, volume) in &self.volumes {
            let new_name = new_name("volumes", &volume.name).cloned();
            let of_others = volume.name.as_ref().filter(|_| volume.external && new_name.is_none());
            let writer = self.services.iter().find(|(_, service)| service.writes_to(key)).map(|(name, _)| name);
            let place = volume.driver_opts.device.as_ref().or(of_others);
            let new = writer.zip(place).map(|(writer, place)| replaced.push(format!("{place} (for {writer})")));
            let entry = json!({
                "external": new.map(|()| RESET),
                "driver_opts": new.map(|()| RESET),
                "name": new_name.or_else(|| of_others.and(new).map(|()| format!("{project}_{key}"))),
            });
            volumes.insert(key.clone(), entry);
        }
        if !replaced.is_empty() {
            notes.push(format!(
                "empty volumes take the place of {}, because checkouts must not write to the same data",
                replaced.join(", ")
            ));
        }

        for (key, network) in &self.networks {
            let members =
                || self.services.iter().filter_map(|(name, service)| Some((name, service.networks.get(key)?)));
            if is_of_others(network) {
                let names: Vec<&str> = members().map(|(name, _)| name.as_str()).collect();
                if let (Some(known), false) = (&network.name, names.is_empty()) {
                    notes.push(format!(
                        "the network {known} is that of the main checkout, too; who connects to {} there may reach \
                         either checkout",
                        names.join(" or ")
                    ));
                }
                continue;
            }
            let has_address = |address: &Address| address.ipv4_address.is_some() || address.ipv6_address.is_some();
            let is_pinned = members().any(|(_, address)| address.as_ref().is_some_and(has_address));
            if is_pinned {
                notes.push(format!(
                    "services have fixed addresses in the network {key}, so the project cannot run in two checkouts at \
                     once"
                ));
            }
            let entry = json!({
                "name": new_name("networks", &network.name),
                "ipam": (!is_pinned && !network.ipam.config.is_empty()).then_some(RESET),
            });
            networks.insert(key.clone(), entry);
        }

        let is_on_host = |(_, service): &(&String, &Service)| service.network_mode.as_deref() == Some("host");
        let on_host: Vec<&str> = self.services.iter().filter(is_on_host).map(|(name, _)| name.as_str()).collect();
        if !on_host.is_empty() {
            notes.push(format!(
                "the ports of {} are the same in every checkout, because of network_mode: host",
                on_host.join(" and ")
            ));
        }
        let parts = [("services", services), ("volumes", volumes), ("networks", networks)];
        let parts = parts.into_iter().map(|(key, part)| (key.to_owned(), part.into())).collect();
        Separation { parts: without_empty(parts), notes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(json: &Value) -> Model {
        serde_json::from_value(json.clone()).unwrap()
    }

    /// What a checkout called `shop-1` gets for a project. The number of every port becomes higher by one.
    fn separate(json: &Value) -> (Value, Vec<String>) {
        let model = model(json);
        let own = model.separate("shop-1", &model.names("shop-1", Some("shop")), |port| Some(port + 1));
        (own.parts.into(), own.notes)
    }

    /// The same for something that nobody needs to know about.
    fn parts(json: &Value) -> Value {
        let (parts, notes) = separate(json);
        assert_eq!(notes, [""; 0]);
        parts
    }

    #[test]
    fn a_project_that_claims_nothing_needs_no_file() {
        let own = parts(&json!({
            "services": {"db": {
                "image": "postgres", "ports": [{"target": 5432}], "networks": {"default": null},
                "volumes": [{"type": "volume", "source": "data", "target": "/data"}]}},
            "volumes": {"data": {"name": "agentree-project_data"}},
            "networks": {"default": {"name": "agentree-project_default", "ipam": {}}}}));
        assert_eq!(own, json!({}));
    }

    #[test]
    fn published_ports_become_others_but_docker_chooses_in_a_range() {
        let ports = json!([{"target": 80, "published": "3000", "host_ip": "127.0.0.1", "protocol": "tcp"},
                           {"target": 53, "published": "5353", "host_ip": "::1", "protocol": "udp"},
                           {"target": 9000, "published": "9000-9010"}, {"target": 9229}]);
        assert_eq!(
            parts(&json!({"services": {"web": {"ports": ports}}})),
            json!({"services": {"web": {
                "ports": ["127.0.0.1:3001:80/tcp", "[::1]:5354:53/udp", "9000-9010:9000/tcp", "9229/tcp"]}}})
        );
    }

    #[test]
    fn without_a_free_port_docker_chooses_one() {
        let ports = json!([{"target": 1, "published": "1"}, {"target": 2, "published": "2", "host_ip": "::1"}]);
        let own = model(&json!({"services": {"web": {"ports": ports}}})).separate("shop-1", &Names::new(), |_| None);
        assert_eq!(own.parts["services"]["web"]["ports"], json!(["1/tcp", "[::1]::2/tcp"]));
    }

    #[test]
    fn a_container_is_still_reached_by_the_name_that_it_has_in_the_main_checkout() {
        let own = parts(&json!({
            "services": {
                "db": {"container_name": "shop-db", "networks": {"default": null, "proxy": null}},
                "web": {"container_name": "agentree-project-web", "networks": {"default": null}}},
            "networks": {"default": {"name": "agentree-project_default"}}}));
        assert_eq!(
            own,
            json!({"services": {"db": {
                "container_name": RESET, "networks": {"default": {"aliases": ["shop-db"]}}}}})
        );
    }

    #[test]
    fn a_volume_of_others_becomes_an_empty_one_if_a_service_writes_to_it() {
        let mount = |name: &str| json!({"type": "volume", "source": name, "target": "/x"});
        let seeds = json!({"type": "volume", "source": "seeds", "target": "/x", "read_only": true});
        let (own, notes) = separate(&json!({
            "services": {"db": {"volumes": [mount("data"), seeds, mount("disk")]}},
            "volumes": {
                "data": {"name": "shop-data", "external": true}, "seeds": {"name": "seeds", "external": true},
                "disk": {"name": "agentree-project_disk", "driver_opts": {"type": "none", "device": "/srv/db"}},
                "fixed": {"name": "shop-fixed"}}}));
        assert_eq!(
            own,
            json!({"volumes": {
                "data": {"external": RESET, "driver_opts": RESET, "name": "shop-1_data"},
                "disk": {"external": RESET, "driver_opts": RESET},
                "fixed": {"name": "shop-1_fixed"}}})
        );
        assert_eq!(
            notes,
            ["empty volumes take the place of shop-data (for db), /srv/db (for db), because checkouts must not write \
              to the same data"]
        );
    }

    #[test]
    fn a_server_does_not_get_a_data_directory_outside_of_the_checkout() {
        let bind = |source: &str, target: &str| json!({"type": "bind", "source": source, "target": target});
        let (own, notes) = separate(&json!({"services": {
            "db": {"volumes": [bind("/srv/pg data", "/var/lib/postgresql/data"), bind("/home/me/.aws", "/root/.aws")]},
            "logs": {"volumes": [
                {"type": "bind", "source": "/srv/logs", "target": "/var/lib/logs", "read_only": true}]}}}));
        let key = own["services"]["db"]["volumes"][0]["source"].as_str().unwrap();
        assert!(key.starts_with("pgdata-"), "{key}");
        assert_eq!(
            own,
            json!({
                "services": {"db": {"volumes": [
                    {"type": "volume", "source": key, "target": "/var/lib/postgresql/data"}]}},
                "volumes": {key: {"name": format!("shop-1_{key}")}}})
        );
        assert!(notes[0].starts_with("empty volumes take the place of /srv/pg data (for db),"), "{notes:?}");
    }

    #[test]
    fn all_services_with_an_image_that_the_project_builds_get_its_new_name() {
        let own = parts(&json!({"services": {
            "web": {"build": {"context": "."}, "image": "shop:dev"}, "worker": {"image": "shop:dev"},
            "db": {"image": "postgres"}, "docs": {"build": {"context": "docs"}}}}));
        assert_eq!(own, json!({"services": {"web": {"image": "shop-1-web"}, "worker": {"image": "shop-1-web"}}}));
    }

    #[test]
    fn what_one_project_makes_has_its_new_name_for_the_others_as_well() {
        let infra = model(&json!({
            "services": {"db": {"build": {}, "image": "shop-db:dev"}},
            "volumes": {"media": {"name": "agentree-project_media"}, "of_others": {"name": "x", "external": true}},
            "networks": {"default": {"name": "agentree-project_default"}, "inner": {"name": "shop-net"}}}));
        let names = infra.names("shop-1-infra", Some("infra"));
        let shop = model(&json!({
            "services": {"web": {
                "image": "shop-db:dev", "container_name": "web", "networks": {"infra": null},
                "volumes": [{"type": "volume", "source": "media", "target": "/media"}]}},
            "volumes": {"media": {"name": "infra_media", "external": true}},
            "networks": {
                "infra": {"name": "infra_default", "external": true}, "net": {"name": "shop-net", "external": true}}}));
        let own = shop.separate("shop-1", &names, |_| None);
        assert_eq!(own.notes, [""; 0]);
        assert_eq!(
            Value::Object(own.parts),
            json!({
                "services": {"web": {
                    "container_name": RESET, "image": "shop-1-infra-db", "networks": {"infra": {"aliases": ["web"]}}}},
                "volumes": {"media": {"name": "shop-1-infra_media"}},
                "networks": {"infra": {"name": "shop-1-infra_default"}, "net": {"name": "shop-1-infra_inner"}}})
        );
        // If a variable decides about the name of the project, only fixed names are known.
        let kinds: Vec<_> = infra.names("shop-1-infra", None).into_keys().collect();
        assert_eq!(kinds, [("images", "shop-db:dev".into()), ("networks", "shop-net".into())]);
    }

    #[test]
    fn a_file_is_tied_to_the_main_checkout_by_whatever_has_the_same_name_or_port_there() {
        let is_tied = |json: Value| {
            let mut model = model(&json);
            // Nobody has said what the second one is in the main checkout.
            let stand_ins = [(WEB, ("PORT".to_owned(), Some(3000))), (7, ("DB_PORT".to_owned(), None))].into();
            model.generalize(Path::new("/src/shop-1"), Path::new("/src/shop-1"), &stand_ins, &Changes::default());
            model.is_tied()
        };
        let port = |published: &str| json!({"services": {"web": {"ports": [{"target": 80, "published": published}]}}});
        let mount = json!({"type": "bind", "source": "/srv/db", "target": "/data"});
        for tied in [
            port("3000"),
            json!({"services": {"web": {"container_name": "web"}}}),
            json!({"services": {"db": {"volumes": [mount]}}}),
            json!({"networks": {"proxy": {"name": "proxy"}}}),
            json!({"volumes": {"data": {"name": "data", "external": true}}}),
            json!({"volumes": {"disk": {"name": "agentree-project_disk", "driver_opts": {"device": "/srv/db"}}}}),
        ] {
            assert!(is_tied(tied.clone()), "{tied}");
        }
        // There is a warning about volumes with fixed names already.
        let volumes = json!({"volumes": {"data": {"name": "shop-data"}, "cache": {"name": "agentree-project_cache"}}});
        assert_eq!(model(&volumes).fixed_volumes().collect::<Vec<_>>(), [("data", "shop-data")]);
        // Compose does not delete what it has not made.
        let of_others = json!({"volumes": {"data": {"name": "shop-data", "external": true}}});
        assert_eq!(model(&of_others).fixed_volumes().count(), 0);
        for free in [port(&WEB.to_string()), port("7"), port("9000-9010"), volumes] {
            assert!(!is_tied(free.clone()), "{free}");
        }
    }

    #[test]
    fn addresses_of_networks_are_left_to_docker_unless_a_service_needs_a_certain_one() {
        let ipam = json!({"config": [{"subnet": "172.31.0.0/24"}]});
        let (own, notes) = separate(&json!({
            "services": {"db": {"networks": {"fixed": {"ipv4_address": "172.31.0.5"}, "inner": null}}},
            "networks": {
                "fixed": {"name": "agentree-project_fixed", "ipam": ipam}, "inner": {"name": "x", "ipam": ipam}}}));
        assert_eq!(own, json!({"networks": {"inner": {"name": "shop-1_inner", "ipam": RESET}}}));
        let expected =
            "services have fixed addresses in the network fixed, so the project cannot run in two checkouts at once";
        assert_eq!(notes, [expected]);
    }

    #[test]
    fn what_checkouts_have_to_share_is_reported() {
        let (own, notes) = separate(&json!({
            "services": {"web": {"networks": {"proxy": null}}, "api": {"network_mode": "host"}},
            "networks": {"proxy": {"name": "proxy", "external": true}}}));
        assert_eq!(own, json!({}));
        assert_eq!(
            notes,
            [
                "the network proxy is that of the main checkout, too; who connects to web there may reach either \
                 checkout",
                "the ports of api are the same in every checkout, because of network_mode: host"
            ]
        );
    }

    /// Numbers that stand for ports of the main checkout.
    const WEB: u16 = 35768;
    const API: u16 = 36768;

    /// What a checkout needs for a service in which Compose has found variables.
    fn with_variables(service: &Value) -> Value {
        let mut model = model(&json!({"services": {"web": service}}));
        let known = [(WEB, ("PORT", Some(3000))), (API, ("API_PORT", Some(4000))), (1, ("UNKNOWN_PORT", None))];
        let stand_ins = known.map(|(number, (name, port))| (number, (name.to_owned(), port))).into();
        let undo = Changes { ports: BTreeMap::from([(20010, 5000)]), ..Changes::default() };
        model.generalize(Path::new("/src/shop-1"), Path::new("/src/shop-1"), &stand_ins, &undo);
        parts(&serde_json::to_value(model).unwrap())["services"]["web"].clone()
    }

    #[test]
    fn a_variable_for_the_port_in_the_container_decides_there_as_well() {
        let port = |port: u16| json!({"target": port, "published": port.to_string()});
        let web = with_variables(&json!({"ports": [port(WEB), port(1), port(20010)]}));
        assert_eq!(web, json!({"ports": ["3001:${PORT:-3000}/tcp", "2:${UNKNOWN_PORT}/tcp", "5001:5000/tcp"]}));
    }

    #[test]
    fn a_port_in_a_name_is_that_of_the_main_checkout() {
        let name = format!("web-{WEB}");
        let mut model = model(&json!({
            "services": {"web": {"container_name": name, "image": format!("shop:{WEB}")}},
            "volumes": {"data": {"name": name}}, "networks": {"default": {"name": name}}}));
        let stand_ins = [(WEB, ("PORT".to_owned(), Some(3000)))].into();
        model.generalize(Path::new("/src/shop-1"), Path::new("/src/shop-1"), &stand_ins, &Changes::default());
        let web = &model.services["web"];
        let names = [&web.container_name, &web.image, &model.volumes["data"].name, &model.networks["default"].name];
        assert_eq!(names.map(|name| name.as_deref().unwrap()), ["web-3000", "shop:3000", "web-3000", "web-3000"]);
    }

    #[test]
    fn environment_files_that_compose_has_not_read_count_as_well() {
        let dir =
            crate::git::testing::repo(&[("a.env", "PORT=1\nHOST=x\n"), ("b.env", "PORT=20010\nAPI_PORT=20010\n")]);
        let files = ["a.env", "b.env", "missing.env"].map(|name| json!({"path": dir.path().join(name)}));
        let ports = json!([{"target": 5000, "published": "80"}]);
        let web = with_variables(&json!({"ports": ports, "env_file": files, "environment": {"API_PORT": "80"}}));
        assert_eq!(web["environment"], json!({"PORT": "5000"}));
    }

    #[test]
    fn a_server_listens_where_the_project_expects_it_whatever_the_settings_say() {
        let port = |target: u16, published: u16| json!([{"target": target, "published": published.to_string()}]);
        let environment = json!({"API_PORT": API.to_string(), "TOKEN": "secret", "OTHER_PORT": "4001"});
        let web = with_variables(&json!({"ports": port(4000, API), "environment": environment}));
        assert_eq!(web, json!({"ports": ["4001:4000/tcp"], "environment": {"API_PORT": "4000"}}));
        // With this one, the others are not for the server, but for example for addresses in its pages.
        let environment = json!({"PORT": "3000", "PUBLIC_PORT": "3000"});
        let web = with_variables(&json!({"ports": port(3000, 80), "environment": environment}));
        assert_eq!(web["environment"], json!({"PORT": "3000"}));
    }

    #[test]
    fn programs_of_others_run_from_images_as_they_are() {
        let bind = |source: &str| json!([{"type": "bind", "source": source, "target": "/x"}]);
        let port = |target: u16, published: u16| json!([{"target": target, "published": published.to_string()}]);
        let mut model = model(&json!({"services": {
            "web": {"image": "node", "working_dir": "/app", "ports": port(3000, 3000)},
            "api": {"build": {"context": "."}, "ports": port(4000, 4000)},
            "pages": {"image": "nginx", "volumes": bind("/src/shop"), "ports": port(80, 8000)},
            "auth": {"image": "keycloak", "volumes": bind("/src/shop/auth"), "ports": port(8080, 8081)},
            "part": {"ports": port(5000, 5000)},
            "mail": {"image": "mailpit", "ports": [{"target": 1025}]}}}));
        let (top, dir) = (Path::new("/src/shop"), Path::new("/src/shop/infra"));
        model.generalize(top, dir, &BTreeMap::new(), &Changes::default());
        assert_eq!(
            (model.is_foreign(), model.foreign_ports().collect::<Vec<_>>()),
            (false, vec![(["auth"; 2], 8081, 8080)])
        );
        assert_eq!(model.own_ports().collect::<Vec<_>>(), [4000, 8000, 3000]);
    }

    #[test]
    fn what_may_be_secret_and_what_is_in_the_checkout_is_not_written_down() {
        let bind = |source: &str| json!({"type": "bind", "source": source, "target": "/data"});
        let mut model = model(&json!({"services": {"web": {
            "environment": {"PASSWORD": "secret", "PORT": "20010", "EMPTY": null},
            "build": {"args": {"TOKEN": "secret"}}, "volumes": [bind("/src/shop-1/data"), bind("/srv/data")]}}}));
        let undo = Changes { ports: BTreeMap::from([(20010, 3000)]), ..Changes::default() };
        model.generalize(Path::new("/src/shop-1"), Path::new("/src/shop-1"), &BTreeMap::new(), &undo);
        let web = &model.services["web"];
        assert_eq!(web.environment, BTreeMap::from([("PORT".to_owned(), Some("3000".to_owned()))]));
        assert_eq!(web.volumes.iter().map(|mount| mount.source.as_deref()).collect::<Vec<_>>(), [Some("/srv/data")]);
        assert!(!serde_json::to_string(&model).unwrap().contains("secret"));
    }

    #[test]
    fn the_file_is_yaml_with_tags_for_compose() {
        let own = model(&json!({"services": {"db": {
            "container_name": "shop-db", "ports": [{"target": 5432, "published": "5432"}]}}}));
        let text = own.separate("shop-1", &Names::new(), Some).file_for("shop-1");
        assert!(text.starts_with("{\n  \"name\": \"shop-1\",\n"), "{text}");
        assert!(
            text.contains("\"container_name\": !reset null,") && text.contains("\"ports\": !override [\n"),
            "{text}"
        );
    }
}
