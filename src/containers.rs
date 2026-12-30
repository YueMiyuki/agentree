//! What Docker has for a checkout: containers, networks, volumes and images of its Compose projects, and other containers
//! that work in it.

use crate::deps::find_program;
use crate::path::canonical;
use crate::procs::{self, Process};
use crate::shell;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;

/// By this label Compose marks everything that it makes.
const LABEL: &str = "com.docker.compose.project";
/// By this one it tells to which directory a container belongs.
const PLACE: &str = "com.docker.compose.project.working_dir";
/// Where Docker listens unless somebody has chosen something else.
const USUAL_SOCKET: &str = if cfg!(windows) { "//./pipe/docker_engine" } else { "/var/run/docker.sock" };
/// A Docker that is just starting may not answer at all.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Docker, or Podman in its place.
pub fn program() -> Option<PathBuf> {
    find_program("docker").or_else(|| find_program("podman"))
}

fn is_installed() -> bool {
    program().is_some()
}

fn docker(args: &[&str]) -> Result<String> {
    let program = program().context("docker is not installed")?;
    let mut command = Command::new(program);
    command.args(args);
    let name = args.first().copied().unwrap_or_default();
    let output = shell::output_within(&mut command, PATIENCE).with_context(|| format!("docker {name} failed"))?;
    let message = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "docker {name} failed: {}", message.trim());
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Things of one kind that the projects have made: what `field` says about each.
fn made_by(projects: &[String], list: &[&str], field: &str) -> Result<Vec<String>> {
    let (filter, format) = (format!("label={LABEL}"), format!("{{{{.{field}}}}} {{{{.Labels}}}}"));
    let listed = docker(&[list, &["--filter", &filter, "--format", &format]].concat())?;
    let made = |line: &str| {
        let (thing, labels) = line.trim().split_once(' ')?;
        // Docker prints `a=b,c=d`, and Podman also `map[a:b c:d]`.
        let mut labels = labels.split([',', ' ', '[', ']']);
        let project = labels.find_map(|label| label.strip_prefix(LABEL)?.strip_prefix(['=', ':']))?;
        projects.iter().any(|known| known == project).then(|| thing.to_owned())
    };
    Ok(listed.lines().filter_map(made).collect())
}

/// The images that were built for a project. Those that others may use, too, because they have another name, stay.
fn built_for(project: &str, has_own_name: impl Fn(&str) -> bool) -> Result<Vec<String>> {
    let filter = format!("label={LABEL}={project}");
    let listed = docker(&["image", "ls", "--filter", &filter, "--format", "{{.Repository}}:{{.Tag}} {{.ID}}"])?;
    let own = |line: &str| {
        let (name, id) = line.trim().split_once(' ')?;
        // What an earlier build has left behind has no name at all.
        let is_unnamed = name == "<none>:<none>";
        if is_unnamed { Some(id.to_owned()) } else { has_own_name(name).then(|| name.to_owned()) }
    };
    Ok(listed.lines().filter_map(own).collect())
}

/// A command that runs a program in a container and passes its input on.
pub fn command_in(container: &str, variables: &[&str], program: &str) -> Result<Command> {
    let mut command = Command::new(self::program().context("docker is not installed")?);
    command.args(["exec", "-i"]).args(variables.iter().flat_map(|name| ["-e", name])).args([container, program]);
    Ok(command)
}

/// The id of the container on this machine in which a connection ends that was made to `port` and comes from `client`
/// for whoever is at its other end.
pub fn behind(port: u16, client: SocketAddr) -> Option<String> {
    publishing(port).into_iter().find(|id| has_connection_from(id, client)).filter(|_| socket().is_some())
}

/// The socket on which Docker listens, or its pipe on Windows. `None` if the containers are on another machine: somebody
/// can choose any with `docker context use`.
fn socket() -> Option<&'static Path> {
    static ADDRESS: OnceLock<String> = OnceLock::new();
    let address = ADDRESS.get_or_init(|| {
        let set = std::env::var("DOCKER_HOST").ok().filter(|address| !address.is_empty());
        let chosen = || docker(&["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"]).ok();
        // Hooks may not have the command in their path, and Podman does not know such a format.
        set.or_else(chosen).unwrap_or_else(|| format!("unix://{USUAL_SOCKET}"))
    });
    let path = address.strip_prefix("unix://").or_else(|| address.strip_prefix("npipe://"));
    path.map(|path| Path::new(path.trim_end()))
}

/// The ids of running containers that a port of this machine may lead to. There can be one for each address.
fn publishing(port: u16) -> Vec<String> {
    let listed = docker(&["ps", "--no-trunc", "--format", "{{.ID}} {{.Ports}}"]).unwrap_or_default();
    let containers = listed.lines().filter_map(|line| line.split_once(' '));
    containers.filter(|(_, ports)| includes(ports, port)).map(|(id, _)| id.to_owned()).collect()
}

/// Whether a port of this machine is in a list such as `0.0.0.0:5432->5432/tcp, [::]:8000-8010->80-90/tcp`.
fn includes(ports: &str, port: u16) -> bool {
    ports.split(", ").filter_map(|entry| entry.split_once("->")).any(|(near, _)| {
        let near = near.rsplit(':').next().unwrap_or(near);
        let (first, last) = near.split_once('-').unwrap_or((near, near));
        first.parse().is_ok_and(|first: u16| first <= port) && last.parse().is_ok_and(|last: u16| port <= last)
    })
}

/// Whether the system of a container knows an open connection that comes from an address.
fn has_connection_from(container: &str, client: SocketAddr) -> bool {
    let table = docker(&["exec", container, "sh", "-c", "cat /proc/net/tcp*"]).unwrap_or_default();
    lists_connection_from(&table, client)
}

/// Looks for an address in the tables `/proc/net/tcp` and `/proc/net/tcp6` of Linux.
fn lists_connection_from(table: &str, client: SocketAddr) -> bool {
    const ESTABLISHED: &str = "01";
    let bytes = match client.ip().to_canonical() {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    };
    // Four bytes at a time, as a number of the processor. The second table lists IPv4 addresses as the end of longer ones.
    let words = bytes.as_chunks().0.iter().map(|word| format!("{:08X}", u32::from_le_bytes(*word)));
    let address = format!("{}:{:04X}", words.collect::<String>(), client.port());
    table.lines().any(|line| {
        let mut fields = line.split_whitespace().skip(2);
        fields.next().is_some_and(|far| far.ends_with(&address)) && fields.next() == Some(ESTABLISHED)
    })
}

/// Names of running containers that use a directory, except for those of the projects: they have it or something in it as
/// a volume, work there in a volume that contains more, or belong to a Compose project there that somebody has called
/// something else.
pub fn working_in(dir: &Path, projects: &[String]) -> Vec<String> {
    // Only a container on this machine can do that, even if somebody works with a Docker elsewhere at the moment.
    let socket = socket().unwrap_or(Path::new(USUAL_SOCKET));
    if is_asleep(socket) {
        return Vec::new();
    }
    let ask = |path: &str| ask(socket, path).ok();
    let is_inside = |path: &Path| is_in(dir, path);
    // A program that looks after the machine has the whole disk as a volume, and does not work in it.
    let works_inside = |container: &Value, source: &Path, place: &Value| {
        let details = ask(&format!("/containers/{}/json", container["Id"].as_str()?))?;
        let below = Path::new(details["Config"]["WorkingDir"].as_str()?).strip_prefix(place.as_str()?).ok()?;
        Some(is_inside(&source.join(below)))
    };
    let is_guest = |container: &&Value| {
        let is_own = projects.iter().any(|project| container["Labels"][LABEL] == **project);
        let has_volume = || {
            container["Mounts"].as_array().into_iter().flatten().any(|volume| {
                let source = directory_of(volume["Source"].as_str().unwrap_or_default());
                let is_above = || canonical(&source).is_ok_and(|source| dir.starts_with(source));
                is_inside(&source)
                    || is_above() && works_inside(container, &source, &volume["Destination"]).unwrap_or(false)
            })
        };
        !is_own && (is_started_in(dir, container) || has_volume())
    };
    let name =
        |container: &Value| container["Names"][0].as_str().unwrap_or("unknown").trim_start_matches('/').to_owned();
    let running = ask("/containers/json").unwrap_or_default();
    running.as_array().into_iter().flatten().filter(is_guest).map(name).collect()
}

/// Whether a path leads into a directory. What it leads to may be gone.
fn is_in(dir: &Path, path: &Path) -> bool {
    path.is_absolute() && canonical(path).unwrap_or_else(|_| path.to_path_buf()).starts_with(dir)
}

/// Whether somebody has started a container of a Compose project in a directory.
fn is_started_in(dir: &Path, container: &Value) -> bool {
    container["Labels"][PLACE].as_str().is_some_and(|place| is_in(dir, Path::new(place)))
}

/// Whether a project has containers, running or not, and all of them were started in a directory. `false` if nobody can
/// tell.
pub fn are_started_in(dir: &Path, project: &str) -> bool {
    let Some(socket) = socket().filter(|socket| !is_asleep(socket)) else { return false };
    // To describe all containers would take Docker twenty times as long.
    let filters = format!("%7B%22label%22%3A%5B%22{LABEL}%3D{project}%22%5D%7D");
    let own = ask(socket, &format!("/containers/json?all=true&filters={filters}")).unwrap_or_default();
    own.as_array().is_some_and(|own| !own.is_empty() && own.iter().all(|container| is_started_in(dir, container)))
}

/// Where a directory is that a container has as a volume. Docker Desktop may tell where its virtual machine sees it.
fn directory_of(source: &str) -> PathBuf {
    let path = ["/host_mnt", "/run/desktop/mnt/host"].iter().find_map(|top| source.strip_prefix(top)).unwrap_or(source);
    // There, a drive of Windows is a directory.
    let on_drive = path.strip_prefix('/').and_then(|path| path.split_once('/')).filter(|_| cfg!(windows));
    on_drive.map_or_else(|| path.into(), |(drive, path)| format!("{drive}:/{path}").into())
}

/// Asks Docker itself. Its command takes three times as long for that, and hooks may not have it in their path.
fn ask(socket: &'static Path, path: &str) -> Result<Value> {
    let question = format!("GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n");
    let (sender, receiver) = mpsc::channel();
    // While Docker starts, it may take a connection and not answer. A pipe has no time limit for that.
    thread::spawn(move || sender.send(talk(socket, &question)));
    let answer = receiver.recv_timeout(Duration::from_secs(3)).context("Docker does not answer")??;
    Ok(serde_json::from_slice(&body_of(&answer).context("Docker has sent only a part of its answer")?)?)
}

/// Says something, and returns all that comes back.
fn talk(socket: &Path, question: &str) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    #[cfg(windows)]
    let mut stream = loop {
        const BUSY: i32 = windows_sys::Win32::Foundation::ERROR_PIPE_BUSY.cast_signed();
        match std::fs::File::options().read(true).write(true).open(socket) {
            // In a moment, Docker is ready for the next one.
            Err(error) if error.raw_os_error() == Some(BUSY) => thread::sleep(Duration::from_millis(10)),
            opened => break opened?,
        }
    };
    stream.write_all(question.as_bytes())?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    Ok(answer)
}

/// The body of an answer in HTTP. It may come in pieces that begin with their length.
fn body_of(answer: &[u8]) -> Option<Vec<u8>> {
    use memchr::memmem;
    fn split<'a>(text: &'a [u8], mark: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
        let at = memmem::find(text, mark)?;
        Some((&text[..at], &text[at + mark.len()..]))
    }
    let (head, mut rest) = split(answer, b"\r\n\r\n")?;
    if memmem::find(&head.to_ascii_lowercase(), b"transfer-encoding: chunked").is_none() {
        return Some(rest.to_vec());
    }
    let mut body = Vec::new();
    while let Some((length, more)) = split(rest, b"\r\n") {
        let length = usize::from_str_radix(str::from_utf8(length).ok()?, 16).ok()?;
        body.extend(more.get(..length)?);
        rest = more.get(length + 2..)?;
    }
    Some(body)
}

/// Whether Docker does not run, but systemd would start it as soon as somebody asks it something.
fn is_asleep(socket: &Path) -> bool {
    let is_docker = |process: &Process| process.name.starts_with("docker");
    let is_of_systemd = socket == Path::new(USUAL_SOCKET) && Path::new("/run/systemd/system").exists();
    is_of_systemd && socket.exists() && !procs::all().iter().any(is_docker)
}

/// Stops the containers of the projects. Their data stays.
pub fn stop(projects: &[String]) -> Result<()> {
    if projects.is_empty() || !is_installed() {
        return Ok(());
    }
    let running = made_by(projects, &["ps"], "ID")?;
    if running.is_empty() {
        return Ok(());
    }
    docker(&["stop"].into_iter().chain(running.iter().map(String::as_str)).collect::<Vec<_>>()).map(drop)
}

/// Whether something that Compose has made for one of the projects has a name of their own. Its file can give a volume a name
/// that is the same in every checkout: the first one that needs it makes it, and then the others work with it as well.
fn has_own_name(projects: &[String], thing: &str) -> bool {
    // Projects of one checkout can share something.
    projects.iter().any(|project| thing.contains(project))
}

/// The names of the volumes that [`remove`] deletes together with the projects. Empty if Docker does not run on this machine.
pub fn volumes_of(projects: &[String]) -> Vec<String> {
    if projects.is_empty() {
        return Vec::new();
    }
    let listed = socket().filter(|socket| !is_asleep(socket)).and_then(|socket| ask(socket, "/volumes").ok());
    let listed = listed.unwrap_or_default();
    let is_theirs = |volume: &&Value| projects.iter().any(|project| volume["Labels"][LABEL] == **project);
    let volumes = listed["Volumes"].as_array().into_iter().flatten().filter(is_theirs);
    let names = volumes.filter_map(|volume| volume["Name"].as_str()).filter(|name| has_own_name(projects, name));
    let mut names: Vec<String> = names.map(str::to_owned).collect();
    names.sort();
    names
}

/// Deletes the containers, networks and volumes of the projects, and the images that were built for them.
pub fn remove(projects: &[String]) -> Result<()> {
    if projects.is_empty() || !is_installed() {
        return Ok(());
    }
    // In this order, because nothing can be deleted as long as something else uses it.
    let kinds: [(&[&str], &str, &[&str]); 3] = [
        (&["ps", "--all"], "ID", &["rm", "--force", "--volumes"]),
        (&["network", "ls"], "Name", &["network", "rm"]),
        (&["volume", "ls"], "Name", &["volume", "rm"]),
    ];
    for (list, field, delete) in kinds {
        let mut found = made_by(projects, list, field)?;
        found.retain(|thing| field == "ID" || has_own_name(projects, thing));
        if !found.is_empty() {
            docker(&delete.iter().copied().chain(found.iter().map(String::as_str)).collect::<Vec<_>>())?;
        }
    }
    for project in projects {
        let images = built_for(project, |name| has_own_name(projects, name))?;
        if !images.is_empty() {
            // Docker refuses to delete an image that a container of somebody else uses.
            let _ = docker(&["image", "rm"].into_iter().chain(images.iter().map(String::as_str)).collect::<Vec<_>>());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_in_pieces_is_put_together() {
        let whole = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n[1,\r\n2,3]\n";
        let pieces = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n[1,\r\n\r\n5\r\n2,3]\n\r\n0\r\n\r\n";
        assert_eq!(
            [&whole[..], pieces].map(body_of),
            [Some(b"[1,\r\n2,3]\n".to_vec()), Some(b"[1,\r\n2,3]\n".to_vec())]
        );
        assert_eq!(body_of(&pieces[..60]), None);
    }

    #[test]
    fn a_published_port_is_found_in_every_notation() {
        let ports = "0.0.0.0:32768->5432/tcp, [::]:32768->5432/tcp, 127.0.0.1:8000-8002->80-82/tcp, 6379/tcp";
        assert_eq!([32768, 8001, 5432, 81, 6379].map(|port| includes(ports, port)), [true, true, false, false, false]);
    }

    #[test]
    fn a_connection_is_found_by_the_address_of_its_client() {
        // A server that listens, a connection to it from 192.168.215.1:49258, one that has ended, and one from ::2.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue\n   \
            0: 00000000:18EB 00000000:0000 0A 00000000:00000000\n   \
            1: 04D7A8C0:18EB 01D7A8C0:C06A 01 00000000:00000000\n   \
            2: 04D7A8C0:18EB 01D7A8C0:C06B 06 00000000:00000000\n   \
            0: 00000000000000000000000001000000:18EB 00000000000000000000000002000000:C06C 01 00000000:00000000\n";
        let clients = ["192.168.215.1:49258", "[::ffff:192.168.215.1]:49258", "[::2]:49260"];
        let others = ["192.168.215.1:49259", "192.168.215.2:49258", "0.0.0.0:0", "192.168.215.4:6379"];
        let is_listed = |client: &str| lists_connection_from(table, client.parse().unwrap());
        assert_eq!(clients.map(is_listed), [true; 3]);
        assert_eq!(others.map(is_listed), [false; 4]);
    }
}
