//! Path helpers.

use crate::fsx;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix, PrefixComponent};
use std::sync::OnceLock;

/// Converts a path as git prints it (bytes, forward slashes) to a native path.
#[cfg(unix)]
pub fn from_git(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

/// Converts a path as git prints it (UTF-8, forward slashes) to a native path.
#[cfg(windows)]
pub fn from_git(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).replace('/', "\\"))
}

/// Resolves links and relative parts. On Windows the result has no `\\?\` prefix, which many programs
/// cannot handle.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let full = std::fs::canonicalize(path)?;
    if cfg!(windows)
        && let Some(text) = full.to_str()
    {
        if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(with_letter(PathBuf::from(format!(r"\\{share}"))));
        }
        if let Some(plain) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(full)
}

/// Whether a path on Windows leads to another computer without the letter of a drive.
pub fn is_remote(path: &Path) -> bool {
    let is_share = |prefix: PrefixComponent| matches!(prefix.kind(), Prefix::UNC(..));
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if is_share(prefix))
}

/// Gives a path on another computer the letter of the network drive that leads there, if there is one. Windows and git
/// resolve the letter, but `cmd.exe` runs nothing in a directory without one.
fn with_letter(path: PathBuf) -> PathBuf {
    static DRIVES: OnceLock<Vec<(char, String)>> = OnceLock::new();
    let Some(text) = path.to_str().filter(|_| is_remote(&path)) else {
        return path;
    };
    let drives = || ('A'..='Z').filter_map(|letter| Some((letter, crate::fsx::share(letter)?))).collect();
    through_drive(text, DRIVES.get_or_init(drives)).unwrap_or(path)
}

/// `drives` are the letters of the network drives and what they stand for.
fn through_drive(path: &str, drives: &[(char, String)]) -> Option<PathBuf> {
    let found = drives.iter().filter_map(|(letter, share)| {
        let (start, rest) = path.split_at_checked(share.len())?;
        let is_there = start.eq_ignore_ascii_case(share) && (rest.is_empty() || rest.starts_with('\\'));
        is_there.then(|| format!(r"{letter}:\{}", rest.trim_start_matches('\\')))
    });
    // The checkouts are next to the repository, so the drive that shows most of the other computer is the best.
    found.max_by_key(String::len).map(PathBuf::from)
}

/// Removes `.` and `..` without looking at the file system. Like [`canonical`], it knows the letters of network drives,
/// so that the paths that git writes into its files can be compared with ours.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            // Git writes `//server/share`.
            Component::Prefix(prefix) => out.push(prefix.as_os_str().to_string_lossy().replace('/', "\\")),
            other => out.push(other),
        }
    }
    with_letter(out)
}

/// The last component as text.
pub fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(OsStr::new("")).to_string_lossy().into_owned()
}

/// Whether two paths are the same, or lead to the same place: because the file system ignores case, or because a
/// directory is mounted twice.
pub fn same(a: &Path, b: &Path) -> bool {
    // The file system cannot tell whether it would take them for the same if there is nothing.
    let are_alike = || a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) && !fsx::exists(a) && !fsx::exists(b);
    a == b || fsx::is_same(a, b) || cfg!(any(windows, target_os = "macos")) && are_alike()
}

/// Whether something is in a directory if links are followed. It may not exist yet.
pub fn leads_into(dir: &Path, path: &Path) -> bool {
    let real = path.ancestors().find_map(|path| canonical(path).ok());
    real.zip(canonical(dir).ok()).is_some_and(|(path, dir)| path.starts_with(dir))
}

/// The path that leads from the directory `from` to `to`. On Windows, that is `to` itself if it is on another drive.
pub fn way(from: &Path, to: &Path) -> PathBuf {
    let shared = from.components().zip(to.components()).take_while(|(a, b)| a == b).count();
    let up = from.components().skip(shared).map(|_| Component::ParentDir).filter(|_| shared > 0);
    up.chain(to.components().skip(shared)).collect()
}

/// Where `path` is since everything around it was moved or copied, and with it a directory from `old` to `new`.
pub fn along(path: &Path, old: &Path, new: &Path) -> PathBuf {
    normalize(&new.join(way(old, path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_parent_directories() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
    }

    #[test]
    fn the_file_system_decides_whether_two_spellings_are_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let [lower, upper] = ["shop", "SHOP"].map(|name| dir.path().join(name));
        assert_eq!(same(&lower, &upper), cfg!(any(windows, target_os = "macos")));
        std::fs::write(&lower, "").unwrap();
        assert_eq!(same(&lower, &upper), upper.exists());
    }

    #[test]
    fn what_was_moved_together_is_in_the_same_place_relative_to_each_other() {
        let [old, new] = ["/code/shop/.git", "/mnt/work/store/.git"].map(Path::new);
        assert_eq!(way(old, Path::new("/code/shop-1")), Path::new("../../shop-1"));
        let paths = ["/code/shop-1", "/code/shop/trees/shop-1", "/trees/shop-1"].map(Path::new);
        let expected = ["/mnt/work/shop-1", "/mnt/work/store/trees/shop-1", "/mnt/trees/shop-1"].map(PathBuf::from);
        assert_eq!(paths.map(|path| along(path, old, new)), expected);
    }

    #[cfg(windows)]
    #[test]
    fn no_way_leads_to_another_drive() {
        assert_eq!(way(Path::new(r"C:\shop"), Path::new(r"D:\shop-1")), Path::new(r"D:\shop-1"));
    }

    #[cfg(windows)]
    #[test]
    fn normalize_writes_a_share_as_windows_does() {
        assert_eq!(normalize(Path::new("//server/share/a/../b")).as_os_str(), r"\\server\share\b");
    }

    #[test]
    fn a_share_gets_the_letter_of_the_drive_that_shows_most_of_it() {
        let drives = [('X', r"\\server\share\deep"), ('Y', r"\\server\share"), ('Z', r"\\server\sha")];
        let drives = drives.map(|(letter, share)| (letter, share.to_owned()));
        let found = |path| through_drive(path, &drives).map(|path| path.to_string_lossy().into_owned());
        assert_eq!(found(r"\\Server\Share\deep\shop").as_deref(), Some(r"Y:\deep\shop"));
        assert_eq!(found(r"\\server\share").as_deref(), Some(r"Y:\"));
        assert_eq!(found(r"\\server\shares\shop"), None);
    }

    #[test]
    fn from_git_keeps_spaces_and_unicode() {
        assert_eq!(from_git("a b/ü.txt".as_bytes()), Path::new("a b").join("ü.txt"));
    }
}
