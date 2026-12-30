//! Finds out whether a server runs on this machine.
//!
//! An address like `localhost:5432` may be the near end of a tunnel to a production server. But every server knows from
//! where somebody is connected to it. If that is our end of the connection, there is nothing in between. If it is not,
//! something passes the connection on. If that is Docker, the connection ends in a container, and the system in there
//! knows it as well.

use crate::{containers, fsx, ports, procs};
use anyhow::{Context, Result};
use std::fs;
use std::net::SocketAddr;
use std::path::Path;

/// What a server says when it is asked over a connection.
#[derive(Debug)]
pub struct Seen<'a> {
    /// The address that leads to it.
    pub host: &'a str,
    pub port: u16,
    /// Our end of the connection. A Unix socket has none.
    pub own_end: Option<SocketAddr>,
    /// What the server knows about the other end.
    pub client: Client,
    /// What no other server says of itself, and this one only until it is started again.
    pub run: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    At(SocketAddr),
    /// It is connected to a Unix socket. The number is that of the server's own process.
    OnSocketOf(u32),
}

/// Where a server runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Here,
    /// In the container with this id, on this machine.
    Container(String),
    /// Wherever a port leads that the user trusts. The server sees this address at our end.
    Trusted(SocketAddr),
}

/// Finds a server. Fails if it may be on another machine, unless its port is one of those in `trusted`.
pub fn find(server: &Seen, trusted: &[u16]) -> Result<Place> {
    let same = |a: SocketAddr, b: SocketAddr| (a.ip().to_canonical(), a.port()) == (b.ip().to_canonical(), b.port());
    let is_postgres = |name: &str| name.contains("postgres") || name.contains("postmaster");
    let is_trusted = trusted.contains(&server.port);
    let found = match server.client {
        Client::At(address) if server.own_end.is_some_and(|own_end| same(own_end, address)) => Some(Place::Here),
        // Before Docker is asked, because that can take long.
        Client::At(address) if is_trusted => Some(Place::Trusted(address)),
        Client::At(address) => container(server, address, &ports::home()?.join("servers")).map(Place::Container),
        Client::OnSocketOf(pid) => {
            let is_here = is_trusted || procs::find(pid).is_some_and(|process| is_postgres(&process.name));
            is_here.then_some(Place::Here)
        }
    };
    found.with_context(|| {
        let (host, port) = (server.host, server.port);
        let name = if host.starts_with('/') { format!("{host}/.s.PGSQL.{port}") } else { format!("{host}:{port}") };
        format!(
            "{name} may lead to another machine: the server there is not connected to us, but to something in between.\n\
             If databases may be made and deleted there, add to {} above all [tables]: trusted-ports = [{port}]",
            crate::config::FILE
        )
    })
}

/// The id of the container that a server runs in, which is connected to `client`. Docker takes longer for the answer than
/// everything else that we do, so it is written down in the directory `known` until the server is started again.
fn container(server: &Seen, client: SocketAddr, known: &Path) -> Option<String> {
    let file = known.join(server.port.to_string());
    let text = fs::read_to_string(&file).unwrap_or_default();
    if let Some((run, id)) = text.split_once('\n')
        && run == server.run
    {
        return Some(id.to_owned());
    }
    let id = containers::behind(server.port, client)?;
    if fs::create_dir_all(known).is_ok() {
        let _ = fsx::write_atomic(&file, format!("{}\n{id}", server.run).as_bytes());
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that sees `client` at the other end while we are at 127.0.0.1:50000. No container has port 1.
    fn server(client: Client) -> Seen<'static> {
        Seen { host: "localhost", port: 1, own_end: "127.0.0.1:50000".parse().ok(), client, run: "monday".into() }
    }

    fn at(address: &str) -> Client {
        Client::At(address.parse().unwrap())
    }

    #[test]
    fn a_server_that_sees_our_own_address_is_on_this_machine() {
        for address in ["127.0.0.1:50000", "[::ffff:127.0.0.1]:50000"] {
            assert_eq!(find(&server(at(address)), &[]).unwrap(), Place::Here);
        }
    }

    #[test]
    fn a_server_that_sees_somebody_else_can_be_anywhere() {
        for address in ["127.0.0.1:50001", "10.0.0.7:50000"] {
            let error = find(&server(at(address)), &[]).unwrap_err().to_string();
            assert!(error.starts_with("localhost:1 may lead to another machine"), "{error}");
            assert!(error.ends_with("trusted-ports = [1]"), "{error}");
        }
    }

    #[test]
    fn a_socket_proves_nothing_without_the_process_of_the_server() {
        // This process is no database server.
        assert!(find(&server(Client::OnSocketOf(std::process::id())), &[]).is_err());
    }

    #[test]
    fn a_trusted_port_may_lead_anywhere() {
        let trusted = Place::Trusted("10.0.0.7:50000".parse().unwrap());
        assert_eq!(find(&server(at("10.0.0.7:50000")), &[1]).unwrap(), trusted);
        assert_eq!(find(&server(Client::OnSocketOf(std::process::id())), &[1]).unwrap(), Place::Here);
    }

    #[test]
    fn a_container_is_known_until_the_server_starts_again() {
        let (known, client) = (tempfile::tempdir().unwrap(), "10.0.0.7:50000".parse().unwrap());
        fs::write(known.path().join("1"), "monday\nc0ffee").unwrap();
        let mut server = server(Client::At(client));
        assert_eq!(container(&server, client, known.path()).as_deref(), Some("c0ffee"));
        server.run = "tuesday".into();
        assert_eq!(container(&server, client, known.path()), None);
    }
}

#[cfg(test)]
pub mod testing {
    use std::io::{Read, Write, copy};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::thread::spawn;

    /// Passes connections on, as `ssh -L` does. Returns the address of the near end.
    pub fn tunnel(near: &str, far: (&str, u16)) -> SocketAddr {
        let listener = TcpListener::bind(near).unwrap();
        let (address, far) = (listener.local_addr().unwrap(), (far.0.to_owned(), far.1));
        spawn(move || {
            listener.incoming().flatten().for_each(|near| pass_on(near.try_clone().unwrap(), near, &far));
        });
        address
    }

    /// The same with a Unix socket at the near end.
    #[cfg(unix)]
    pub fn tunnel_from_socket(near: &std::path::Path, far: (&str, u16)) {
        let listener = std::os::unix::net::UnixListener::bind(near).unwrap();
        let far = (far.0.to_owned(), far.1);
        spawn(move || {
            listener.incoming().flatten().for_each(|near| pass_on(near.try_clone().unwrap(), near, &far));
        });
    }

    /// `from` and `back` are the two directions of one connection.
    fn pass_on(mut from: impl Read + Send + 'static, mut back: impl Write + Send + 'static, far: &(String, u16)) {
        let far = TcpStream::connect((far.0.as_str(), far.1)).unwrap();
        let answers = far.try_clone().unwrap();
        spawn(move || copy(&mut from, &mut &far).and_then(|_| far.shutdown(Shutdown::Write)));
        spawn(move || copy(&mut &answers, &mut back));
    }
}
