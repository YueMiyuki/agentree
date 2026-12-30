//! The registry, shared by all repositories of this user on this machine: who has which block of ports, and where each
//! repository is.

use crate::fsx;
use crate::lock::Lock;
use crate::path::same;
use crate::state::random;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Number of ports that every environment gets.
pub const BLOCK: u16 = 10;

/// Blocks start here. The range is below the ports that Linux, macOS and Windows hand out to outgoing
/// connections, below Kubernetes node ports, and free of ports that browsers refuse to open.
const RANGE: Range<u16> = 20_010..30_000;

/// Ports in the range that well-known programs use by default: Fluentd and Serena, RabbitMQ, Vite hot
/// reload, CockroachDB, Redis Sentinel, MongoDB.
const TAKEN: [u16; 12] =
    [24_224, 24_225, 24_226, 24_282, 24_678, 25_672, 26_257, 26_379, 27_017, 27_018, 27_019, 28_017];

pub struct Registry {
    home: PathBuf,
}

/// How this system has last seen a repository. The repository itself cannot tell: a copy of it would say the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sight {
    /// Git's directory.
    pub path: PathBuf,
    /// When a certain file in it was last changed, in nanoseconds since 1970. We never change it, and moving the repository
    /// does not either. A copy has another time, because no program can choose this one.
    pub changed: i64,
    /// The number of that file on its volume. Other programs may change the time, but only a copy is another file as well.
    pub number: Option<String>,
}

/// What helps if there is no place for that state.
const HOME_ADVICE: &str = "set AGENTREE_HOME to a directory that you may write to";

/// The directory for state that is shared between repositories.
pub fn home() -> Result<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|value: &OsString| !value.is_empty()).map(PathBuf::from);
    if let Some(home) = var("AGENTREE_HOME") {
        ensure!(home.is_absolute(), "AGENTREE_HOME must be an absolute path");
        return Ok(home);
    }
    if cfg!(windows) {
        // Not in AppData: packaged apps see a private copy of that directory.
        return Ok(var("USERPROFILE").context("USERPROFILE is not set")?.join(".agentree"));
    }
    let state = var("XDG_STATE_HOME").filter(|path| path.is_absolute());
    Ok(match state {
        Some(state) => state.join("agentree"),
        None => var("HOME").with_context(|| format!("HOME is not set; {HOME_ADVICE}"))?.join(".local/state/agentree"),
    })
}

/// The file for the last number of a checkout whose path is `place` with that number. Another clone of the same name
/// may be deleted, moved, or have its checkouts in the same directory. `None` if there cannot be such a file.
pub fn last_number_at(place: &Path) -> Option<PathBuf> {
    let dir = home().ok()?.join("numbers");
    fs::create_dir_all(&dir).ok()?;
    let digest = Sha256::digest(place.as_os_str().as_encoded_bytes());
    Some(dir.join(digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect::<String>()))
}

impl Registry {
    pub fn open() -> Result<Self> {
        Self::at(home()?)
    }

    fn at(home: PathBuf) -> Result<Self> {
        let ports = home.join("ports");
        fs::create_dir_all(&ports).with_context(|| format!("cannot create {}; {HOME_ADVICE}", ports.display()))?;
        Ok(Self { home })
    }

    fn entry(&self, base: u16) -> PathBuf {
        self.home.join("ports").join(base.to_string())
    }

    /// Random digits that tell this registry from those of other systems.
    pub fn id(&self) -> Result<String> {
        let file = self.home.join("id");
        let read = || fs::read_to_string(&file);
        read().or_else(|_| {
            let _lock = Lock::take(&self.home.join("lock"))?;
            // Somebody else may have been faster.
            read().or_else(|_| {
                let id = format!("{:08x}", random() >> 32);
                fsx::write_lasting(&file, id.as_bytes()).map(|()| id)
            })
        })
    }

    /// The file that says where the repository with this key is.
    fn place(&self, key: &str) -> PathBuf {
        self.home.join("repositories").join(key)
    }

    pub fn sight(&self, key: &str) -> Option<Sight> {
        serde_json::from_slice(&fs::read(self.place(key)).ok()?).ok()
    }

    pub fn write_sight(&self, key: &str, sight: &Sight) -> Result<()> {
        fsx::write_atomic(&self.place(key), &serde_json::to_vec_pretty(sight)?)
    }

    /// Reserves the lowest free block for the environment whose state is kept in the file `owner`. Blocks in
    /// `known` are taken, whatever the registry says: somebody may have deleted it.
    pub fn claim(&self, owner: &Path, known: &[u16]) -> Result<u16> {
        let _lock = Lock::take(&self.home.join("lock"))?;
        let is_allowed = |base: &u16| {
            let block = *base..*base + BLOCK;
            !known.contains(base) && !TAKEN.iter().any(|port| block.contains(port))
        };
        let is_usable = |base: &u16| (*base..*base + BLOCK).all(is_free);
        let blocks = || RANGE.step_by(BLOCK.into()).filter(is_allowed);
        let unused = blocks().filter(|base| !fsx::exists(&self.entry(*base))).find(is_usable);
        // An owner that is missing may have been moved together with its repository. So such a block is given away only
        // if there is no other, and the oldest one first.
        let abandoned = || {
            let age = |base: &u16| fsx::meta(&self.entry(*base)).map_or(0, |meta| meta.mtime);
            let mut blocks: Vec<u16> = blocks().filter(|base| self.owner(*base).is_none()).collect();
            blocks.sort_by_cached_key(age);
            blocks.into_iter().find(is_usable)
        };
        let base = unused.or_else(abandoned).with_context(|| {
            format!(
                "all ports from {} to {} belong to checkouts; delete some with: agentree rm <branch>",
                RANGE.start, RANGE.end
            )
        })?;
        fsx::write_atomic(&self.entry(base), owner.to_string_lossy().as_bytes())?;
        Ok(base)
    }

    /// The state files of all environments on this machine.
    pub fn owners(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(self.home.join("ports")).into_iter().flatten().flatten();
        entries.filter_map(|entry| fs::read_to_string(entry.path()).ok()).map(PathBuf::from).collect()
    }

    /// Whose state file the registry names for a block.
    fn named(&self, base: u16) -> Option<PathBuf> {
        fs::read_to_string(self.entry(base)).ok().map(PathBuf::from)
    }

    /// The same, but only if that environment still exists, or may exist where we are not allowed to look.
    fn owner(&self, base: u16) -> Option<PathBuf> {
        self.named(base).filter(|owner| !fsx::is_gone(owner))
    }

    /// Whether another environment than `owner` has a block. The repository may have been mounted in another place.
    fn is_given_away(&self, base: u16, owner: &Path) -> bool {
        self.owner(base).is_some_and(|known| !same(&known, owner))
    }

    /// Whether the block belongs to `owner`. Restores the entry if it got lost.
    pub fn confirm(&self, base: u16, owner: &Path) -> Result<bool> {
        // Not every environment has ports.
        if base == 0 {
            return Ok(false);
        }
        let _lock = Lock::take(&self.home.join("lock"))?;
        if self.is_given_away(base, owner) {
            return Ok(false);
        }
        if self.named(base).as_deref() != Some(owner) {
            fsx::write_atomic(&self.entry(base), owner.to_string_lossy().as_bytes())?;
        }
        Ok(true)
    }

    /// Gives the block of one environment to another one. Whose it is, the caller has found out with [`Self::confirm`].
    pub fn hand_over(&self, base: u16, to: &Path) -> Result<()> {
        let _lock = Lock::take(&self.home.join("lock"))?;
        fsx::write_atomic(&self.entry(base), to.to_string_lossy().as_bytes())
    }

    /// Gives a block back, unless somebody else has it.
    pub fn release(&self, base: u16, owner: &Path) -> Result<()> {
        let _lock = Lock::take(&self.home.join("lock"))?;
        let is_ours = self.named(base).is_some_and(|known| same(&known, owner));
        if is_ours { fsx::remove(&self.entry(base)) } else { Ok(()) }
    }
}

/// Whether `owner` has a block, and nobody else has it. If the registry cannot be asked, for example in a sandbox,
/// everything is as we have left it.
pub fn are_ours(base: u16, owner: &Path) -> bool {
    Registry::open().and_then(|registry| registry.confirm(base, owner)).unwrap_or(base != 0)
}

/// The same as far as the registry knows, for whoever only wants to show it: nothing is restored, and nobody has to wait.
pub fn seem_ours(base: u16, owner: &Path) -> bool {
    base != 0 && !Registry::open().is_ok_and(|registry| registry.is_given_away(base, owner))
}

/// Whether a server could take the port on every address.
///
/// One attempt is not enough: macOS and Windows let a second server take a port that another one
/// holds on a different address, and IPv4 and IPv6 are separate.
pub fn is_free(port: u16) -> bool {
    let is_free_now = || {
        // On Windows, an attempt does not notice a server on a single address.
        let has_server = cfg!(windows) && !crate::procs::listening_on(port..port + 1).is_empty();
        !has_server
            && can_take(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
            && can_take(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))
    };
    // Another program may be asking the same question, which takes the port for a moment.
    (0..3).any(|attempt| {
        std::thread::sleep(Duration::from_millis(attempt * 2));
        is_free_now()
    })
}

fn can_take(address: SocketAddr) -> bool {
    // Other errors say nothing about the port. Without IPv6, for example, nothing can hold it there.
    let is_taken = |error: io::Error| error.raw_os_error().is_some_and(|code| os::TAKEN.contains(&code));
    !os::take(address).is_err_and(is_taken)
}

#[cfg(unix)]
mod os {
    use std::io;
    use std::net::SocketAddr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub const TAKEN: [i32; 2] = [libc::EADDRINUSE, libc::EACCES];

    /// Takes a port without listening on it, and without `SO_REUSEADDR`, which the standard library always sets and which
    /// would let the attempt succeed next to an existing server.
    pub fn take(address: SocketAddr) -> io::Result<OwnedFd> {
        let family = if address.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
        // SAFETY: plain system call; the result is checked before use.
        let raw = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new descriptor that nothing else owns.
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };
        let length = |size: usize| libc::socklen_t::try_from(size).unwrap_or(0);
        let result = match address {
            SocketAddr::V4(v4) => {
                // SAFETY: all-zero bytes are a valid sockaddr_in.
                let mut name: libc::sockaddr_in = unsafe { std::mem::zeroed() };
                name.sin_family = libc::AF_INET as libc::sa_family_t;
                name.sin_port = v4.port().to_be();
                name.sin_addr.s_addr = u32::from(*v4.ip()).to_be();
                // SAFETY: `name` is a sockaddr_in and its size is passed along.
                unsafe { libc::bind(socket.as_raw_fd(), (&raw const name).cast(), length(size_of_val(&name))) }
            }
            SocketAddr::V6(v6) => {
                let on: libc::c_int = 1;
                // SAFETY: the option value is a C int and its size is passed along.
                unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::IPPROTO_IPV6,
                        libc::IPV6_V6ONLY,
                        (&raw const on).cast(),
                        length(size_of_val(&on)),
                    );
                }
                // SAFETY: all-zero bytes are a valid sockaddr_in6.
                let mut name: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
                name.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                name.sin6_port = v6.port().to_be();
                name.sin6_addr.s6_addr = v6.ip().octets();
                // SAFETY: `name` is a sockaddr_in6 and its size is passed along.
                unsafe { libc::bind(socket.as_raw_fd(), (&raw const name).cast(), length(size_of_val(&name))) }
            }
        };
        if result == 0 { Ok(socket) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(windows)]
mod os {
    use std::io;
    use std::net::SocketAddr;
    use std::os::windows::io::{FromRawSocket, OwnedSocket, RawSocket};
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, INVALID_SOCKET, SOCK_STREAM, SOCKADDR_IN, SOCKADDR_IN6, WSA_FLAG_NO_HANDLE_INHERIT, WSADATA,
        WSAEACCES, WSAEADDRINUSE, WSASocketW, WSAStartup, bind,
    };

    /// The second one also stands for the ranges of ports that Hyper-V reserves.
    pub const TAKEN: [i32; 2] = [WSAEADDRINUSE, WSAEACCES];

    /// Takes a port without listening on it. The standard library would do both, and the firewall asks the user about every
    /// program that listens. `address` must stand for all addresses of its family.
    pub fn take(address: SocketAddr) -> io::Result<OwnedSocket> {
        let (family, size) = match address {
            SocketAddr::V4(_) => (AF_INET, size_of::<SOCKADDR_IN>()),
            SocketAddr::V6(_) => (AF_INET6, size_of::<SOCKADDR_IN6>()),
        };
        // The names of both families begin with these two, and zeros stand for all addresses.
        let name = SOCKADDR_IN6 { sin6_family: family, sin6_port: address.port().to_be(), ..Default::default() };
        // SAFETY: the structure is the one that the function expects; the result is checked before use.
        let raw = unsafe {
            WSAStartup(0x0202, &mut WSADATA::default());
            WSASocketW(family.into(), SOCK_STREAM, 0, std::ptr::null(), 0, WSA_FLAG_NO_HANDLE_INHERIT)
        };
        if raw == INVALID_SOCKET {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a new socket that nothing else owns.
        let socket = unsafe { OwnedSocket::from_raw_socket(raw as RawSocket) };
        // SAFETY: the socket is open, and `name` has at least `size` bytes.
        let result = unsafe { bind(raw, (&raw const name).cast(), i32::try_from(size).unwrap_or(0)) };
        if result == 0 { Ok(socket) } else { Err(io::Error::last_os_error()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn registry() -> (tempfile::TempDir, Registry) {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::at(dir.path().join("home")).unwrap();
        (dir, registry)
    }

    fn owner(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, "").unwrap();
        path
    }

    #[test]
    fn a_registry_keeps_its_id_and_no_other_one_has_it() {
        let ((_first, one), (_second, other)) = (registry(), registry());
        let id = one.id().unwrap();
        assert_eq!((id.len(), &one.id().unwrap()), (8, &id));
        assert_ne!(other.id().unwrap(), id);
    }

    #[test]
    fn claim_gives_every_owner_another_block() {
        let (dir, registry) = registry();
        let (a, b) = (registry.claim(&owner(&dir, "a"), &[]).unwrap(), registry.claim(&owner(&dir, "b"), &[]).unwrap());
        assert!(a.abs_diff(b) >= BLOCK, "{a} and {b}");
    }

    #[test]
    fn a_block_is_free_again_when_its_environment_is_deleted() {
        let (dir, registry) = registry();
        let first = owner(&dir, "a");
        let base = registry.claim(&first, &[]).unwrap();
        assert!(registry.owner(base).is_some());
        fs::remove_file(first).unwrap();
        assert!(registry.owner(base).is_none());
    }

    #[test]
    fn a_block_whose_owner_is_missing_is_given_away_last() {
        let (dir, registry) = registry();
        let first = owner(&dir, "a");
        // Other tests try the lowest ports at the same moment.
        let low: Vec<u16> = RANGE.step_by(BLOCK.into()).take(900).collect();
        let base = registry.claim(&first, &low).unwrap();
        fs::rename(&first, dir.path().join("moved")).unwrap();
        assert_ne!(registry.claim(&owner(&dir, "b"), &low).unwrap(), base);
        let others: Vec<u16> = RANGE.step_by(BLOCK.into()).filter(|other| *other != base).collect();
        assert_eq!(registry.claim(&owner(&dir, "c"), &others).unwrap(), base);
    }

    /// Such as that of another user.
    #[cfg(unix)]
    #[test]
    fn a_block_stays_with_an_owner_that_cannot_be_seen() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, registry) = registry();
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        let base = registry.claim(&owner(&dir, "closed/a"), &[]).unwrap();
        let set_mode = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o000);
        let is_given_away = registry.confirm(base, &owner(&dir, "b"));
        set_mode(0o755);
        assert!(!is_given_away.unwrap());
    }

    #[test]
    fn claim_passes_over_blocks_that_the_registry_has_forgotten() {
        let (dir, registry) = registry();
        let base = registry.claim(&owner(&dir, "a"), &[]).unwrap();
        registry.release(base, &owner(&dir, "a")).unwrap();
        assert_ne!(registry.claim(&owner(&dir, "b"), &[base]).unwrap(), base);
    }

    #[test]
    fn claim_never_hands_out_a_block_twice_to_parallel_callers() {
        let (dir, registry) = registry();
        let owners: Vec<_> = (0..16).map(|i| owner(&dir, &i.to_string())).collect();
        let mut bases: Vec<u16> = std::thread::scope(|scope| {
            let handles: Vec<_> =
                owners.iter().map(|owner| scope.spawn(|| registry.claim(owner, &[]).unwrap())).collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect()
        });
        bases.sort_unstable();
        bases.dedup();
        assert_eq!(bases.len(), 16);
    }

    #[test]
    fn confirm_refuses_a_block_that_another_environment_has() {
        let (dir, registry) = registry();
        let base = registry.claim(&owner(&dir, "a"), &[]).unwrap();
        assert!(!registry.confirm(base, &owner(&dir, "b")).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn confirm_knows_an_environment_that_is_seen_from_another_place() {
        let (dir, registry) = registry();
        let base = registry.claim(&owner(&dir, "a"), &[]).unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("mount")).unwrap();
        assert!(registry.confirm(base, &dir.path().join("mount/a")).unwrap());
    }

    #[test]
    fn a_port_is_not_free_while_any_address_has_a_server() {
        for address in ["127.0.0.1:0", "0.0.0.0:0", "[::1]:0", "[::]:0"] {
            // Machines without IPv6 cannot run half of this test.
            let Ok(server) = TcpListener::bind(address) else {
                continue;
            };
            assert!(!is_free(server.local_addr().unwrap().port()), "{address}");
        }
    }

    #[test]
    fn a_port_is_taken_without_listening_on_it() {
        // Only this type tells the number.
        let socket = TcpListener::from(os::take(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).unwrap());
        let port = socket.local_addr().unwrap().port();
        let listening = crate::procs::listening_on(port..port + 1);
        assert!(!listening.iter().any(|(_, process)| process.pid == std::process::id()));
    }

    #[test]
    fn an_unused_port_is_free() {
        let port = || TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        // A program that another test starts has everything open that we have, until it begins to run.
        assert!((0..10).any(|_| is_free(port())));
    }
}
