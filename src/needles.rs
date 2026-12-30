//! Finds the paths of checkouts in texts, whatever way they are written, and changes them.
//!
//! A program writes the path by which it was started, and that need not be the one that the system gives: `~/code`
//! can be a link to another disk, `/tmp` is one on macOS, a drive can be made with `subst`, and where the case of
//! letters does not matter, somebody has typed another one. No list of such cases is complete. So a text is
//! searched for the name of the checkout, and the system is asked whether what is in front of it leads to the
//! directory that contains the checkout.

use crate::dotenv::percent_decode;
use crate::path::{canonical, file_name};
use crate::{fsx, shell};
use memchr::{memchr_iter, memchr2_iter};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::sync::{OnceLock, PoisonError, RwLock};

/// Paths are not longer than this on macOS, and hardly ever elsewhere.
const LONGEST: usize = 1024;
/// How people write their own directory for shells and editors.
const HOMES: [&str; 6] = ["~", "$HOME", "${HOME}", "${env:HOME}", "%USERPROFILE%", "$env:USERPROFILE"];

/// How a text writes characters that have a meaning of their own in its format.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Notation {
    Plain,
    /// `/my%20code`
    Url,
    /// `\/caf\u00e9`
    Json,
    /// `/my\ code`
    Shell,
}

impl Notation {
    const ALL: [Self; 4] = [Self::Plain, Self::Url, Self::Json, Self::Shell];

    /// What a part of a text means. `None` if nothing in it belongs to this notation.
    fn read(self, text: &str) -> Option<String> {
        match self {
            Self::Plain => Some(text.to_owned()),
            Self::Url => text.contains('%').then(|| percent_decode(text)),
            Self::Json if text.contains('\\') => serde_json::from_str(&format!("\"{text}\"")).ok(),
            Self::Shell if text.contains('\\') => Some(text.replace('\\', "")),
            Self::Json | Self::Shell => None,
        }
    }

    fn write(self, name: &str) -> String {
        let mut out = String::with_capacity(name.len());
        for c in name.chars() {
            match self {
                _ if c.is_ascii_alphanumeric() || "-_.~:".contains(c) => out.push(c),
                Self::Url => c.encode_utf8(&mut [0; 4]).bytes().for_each(|byte| out.push_str(&format!("%{byte:02X}"))),
                Self::Json if !c.is_ascii() => {
                    c.encode_utf16(&mut [0; 2]).iter().for_each(|unit| out.push_str(&format!("\\u{unit:04x}")));
                }
                Self::Shell if c.is_ascii() => out.extend(['\\', c]),
                _ => out.push(c),
            }
        }
        out
    }

    fn write_path(self, path: &Path, separator: &str) -> String {
        let parts: Vec<String> = path.to_string_lossy().split(MAIN_SEPARATOR).map(|part| self.write(part)).collect();
        parts.join(separator)
    }
}

/// How the text in front of the name of a place leads there.
#[derive(Clone, Copy)]
struct Way {
    notation: Notation,
    /// It is the directory that contains the place, and not one with a link to the place.
    is_direct: bool,
}

/// A directory that texts may mention.
#[derive(Default)]
struct Place {
    path: PathBuf,
    /// What replaces its name if the new place is in the same directory, or somewhere below it.
    new_name: Option<PathBuf>,
    /// Its own name in each notation.
    names: Vec<(Notation, String)>,
    /// Whether the system also finds it if letters of its name have another case.
    ignores_case: bool,
    /// What the system has said about other ways to write the path.
    known: RwLock<HashMap<String, Option<Way>>>,
    /// Longer names of what is beside it, such as `shop-api`.
    longer: OnceLock<Vec<String>>,
    /// The names of what is in it.
    inside: OnceLock<Vec<String>>,
}

/// A path in a text that leads to a place.
struct Mention<'a> {
    place: &'a Place,
    way: Way,
    start: usize,
    /// Where the name of the place begins.
    name: usize,
    end: usize,
}

/// Paths that lead to some places, and what they are changed to.
pub struct Needles {
    places: Vec<Place>,
    root: PathBuf,
    to: PathBuf,
}

impl Needles {
    pub fn new(from: &Path, to: &Path) -> Self {
        Self::from_all(&[from.to_path_buf()], to)
    }

    /// For texts that may lead to several places. The first of them is the root.
    pub fn from_all(from: &[PathBuf], to: &Path) -> Self {
        // What leads to the new place already is looked for as well, because it must stay, even inside of an old place.
        let places = from.iter().cloned().chain([to.to_path_buf()]).chain(detour(from));
        Self {
            places: places.map(|place| Place::new(place, to)).collect(),
            root: from.first().cloned().unwrap_or_default(),
            to: to.to_path_buf(),
        }
    }

    /// The old path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where something is after the move. Only what is in the old place moves.
    pub fn moved(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.root).map_or_else(|_| path.to_path_buf(), |inside| self.to.join(inside))
    }

    /// Where each occurrence of an old path in a program or a database ends, even if another text follows without anything
    /// between them.
    pub fn ends<'a>(&'a self, data: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
        let old = || self.places.iter().filter(|place| place.path != self.to);
        let separators = memchr2_iter(b'/', MAIN_SEPARATOR as u8, data);
        separators.filter_map(move |at| old().find_map(|place| place.end_in_data(data, at)))
    }

    pub fn occur_in(&self, text: &[u8]) -> bool {
        self.mentions(text).any(|mention| mention.place.path != self.to)
    }

    /// Makes a text lead to the new place where it leads to an old one.
    pub fn replace(&self, text: &[u8]) -> Vec<u8> {
        let mut found: Vec<Mention> = self.mentions(text).collect();
        // One path may begin with another one. The longer one is meant.
        found.sort_unstable_by_key(|mention| (mention.start, Reverse(mention.end)));
        let mut out = Vec::with_capacity(text.len() + 64);
        let mut done = 0;
        for mention in found {
            if mention.start >= done {
                let (from, new) = self.change(text, &mention);
                out.extend_from_slice(&text[done..from]);
                out.extend_from_slice(new.as_bytes());
                done = mention.end;
            }
        }
        out.extend_from_slice(&text[done..]);
        out
    }

    /// The same for a text in memory. `None` if nothing in it leads to an old place.
    pub fn redirect(&self, text: &str) -> Option<String> {
        String::from_utf8(self.replace(text.as_bytes())).ok().filter(|new| new != text)
    }

    fn mentions<'a>(&'a self, text: &'a [u8]) -> impl Iterator<Item = Mention<'a>> {
        let separators = memchr2_iter(b'/', MAIN_SEPARATOR as u8, text);
        separators.filter_map(|at| self.places.iter().find_map(|place| place.mention(text, at)))
    }

    /// What takes the place of the end of a mention, and where that begins. The way to an old place stays as somebody
    /// has written it if it leads to the new one as well.
    fn change(&self, text: &[u8], mention: &Mention) -> (usize, String) {
        if mention.place.path == self.to {
            return (mention.end, String::new());
        }
        let separator = separator(&text[..mention.name]);
        match mention.place.new_name.as_ref().filter(|_| mention.way.is_direct) {
            Some(name) => (mention.name, mention.way.notation.write_path(name, separator)),
            None => (mention.start, mention.way.notation.write_path(&self.to, separator)),
        }
    }
}

impl Place {
    fn new(path: PathBuf, to: &Path) -> Self {
        let name = file_name(&path);
        let has_small = name.contains(|c: char| c.is_ascii_lowercase());
        let other = if has_small { name.to_ascii_uppercase() } else { name.to_ascii_lowercase() };
        let ignores_case = other != name && fsx::is_same(&path.with_file_name(other), &path);
        let mut names: Vec<(Notation, String)> = Vec::new();
        for notation in Notation::ALL {
            let written = notation.write(&name);
            if !written.is_empty() && names.iter().all(|(_, other)| *other != written) {
                names.push((notation, written));
            }
        }
        let new_name = path.parent().and_then(|parent| to.strip_prefix(parent).ok()).map(Path::to_path_buf);
        Self { path, new_name, names, ignores_case, ..Self::default() }
    }

    /// The notation of the name of this place, if that begins at `at`, and where it ends.
    fn name_at(&self, text: &[u8], at: usize) -> Option<(Notation, usize)> {
        self.names.iter().find_map(|(notation, written)| {
            let found = text.get(at..at + written.len())?;
            let is_name =
                found == written.as_bytes() || (self.ignores_case && found.eq_ignore_ascii_case(written.as_bytes()));
            is_name.then_some((*notation, at + written.len()))
        })
    }

    /// Where the path to this place ends in a program or a database in which the separator at `at` is in front of the name.
    /// Texts follow each other there without anything between them, so the path can begin at every separator, and the name
    /// can go on with the next text, unless something beside this place has such a name.
    fn end_in_data(&self, data: &[u8], at: usize) -> Option<usize> {
        let name = at + 1;
        let (_, end) = self.name_at(data, name)?;
        let floor = at.saturating_sub(LONGEST);
        let first = floor + data[floor..at].iter().rposition(is_outside).map_or(0, |other| other + 1);
        let above = self.path.parent()?.to_string_lossy().replace('\\', "/");
        let is_above = |dir: &[u8]| {
            let written = dir.iter().map(|b| if is_separator(b) { b'/' } else { *b });
            written.eq(above.trim_end_matches('/').bytes().chain(*b"/"))
        };
        let is_start = |start: &usize| match &data[*start..name] {
            dir @ [b'/' | b'\\', ..] => is_above(dir) || (cfg!(unix) && is_at_top(dir)),
            [letter, b':', b'/' | b'\\', ..] => cfg!(windows) && letter.is_ascii_alphabetic(),
            _ => false,
        };
        let start = (first..name).filter(is_start).find(|start| self.way(&data[*start..name]).is_some())?;
        // Directly below the root, only a slash is in front of the name, as in the middle of `library/alloc/src/vec/mod.rs`.
        // If another text ends there instead, what follows is something in this place.
        let is_unsure = start == at && data.get(end).is_some_and(is_separator) && self.mention(data, at).is_none();
        if is_unsure && !self.has(&data[end + 1..]) {
            return None;
        }
        let is_longer = |other: &String| other.len() > file_name(&self.path).len();
        let beside = || self.path.parent().map(names_in).unwrap_or_default().into_iter().filter(is_longer).collect();
        let is_ours = !self.longer.get_or_init(beside).iter().any(|other| data[name..].starts_with(other.as_bytes()));
        is_ours.then_some(end)
    }

    /// Whether a text begins with the name of something in this place. If the place is gone, that may be so.
    fn has(&self, text: &[u8]) -> bool {
        let names = self.inside.get_or_init(|| names_in(&self.path));
        let mut after = names.iter().filter_map(|name| text.strip_prefix(name.as_bytes()));
        // Another text can follow the name, but this would be a longer one.
        names.is_empty() || after.any(|rest| rest.first().is_none_or(|b| !b".-_".contains(b)))
    }

    /// The path to this place in which the separator at `at` is in front of the name.
    fn mention(&self, text: &[u8], at: usize) -> Option<Mention<'_>> {
        let name = at + 1;
        let (notation, end) = self.name_at(text, name).filter(|(_, end)| ends_name(text, *end))?;
        let floor = at.saturating_sub(LONGEST);
        let mut last = at;
        while is_separator(&text[last]) {
            let first = floor + text[floor..last].iter().rposition(|b| !is_separator(b)).map_or(0, |other| other + 1);
            if let Some(start) = path_start(text, first, last) {
                if let Some(mut way) = self.way(&text[start..name]) {
                    if notation != Notation::Plain {
                        way.notation = notation;
                    }
                    return Some(Mention { place: self, way, start, name, end });
                }
                // No name ends with one of these, so the path does not begin further to the left either.
                if text[..first].last().is_none_or(|b| b" =:,;".contains(b)) {
                    break;
                }
            }
            last = floor + text[floor..first].iter().rposition(|b| is_separator(b) || is_outside(b))?;
        }
        None
    }

    /// How a directory in a text leads here if the name of this place follows.
    fn way(&self, dir: &[u8]) -> Option<Way> {
        let dir = std::str::from_utf8(dir).ok()?;
        if let Some(way) = self.known.read().unwrap_or_else(PoisonError::into_inner).get(dir) {
            return *way;
        }
        let parent = self.path.parent()?;
        let way = Notation::ALL.into_iter().find_map(|notation| {
            let dir = expanded(&notation.read(dir)?);
            let is_direct = leads_to(&dir, parent);
            let leads_here = is_direct || leads_to(&dir.join(file_name(&self.path)), &self.path);
            leads_here.then_some(Way { notation, is_direct })
        });
        self.known.write().unwrap_or_else(PoisonError::into_inner).insert(dir.to_owned(), way);
        way
    }
}

/// Another path to one of these places: the one by which we have come there, through a link or a drive.
fn detour(places: &[PathBuf]) -> Option<PathBuf> {
    // On Unix, only the shell knows about links on the way.
    let here = if cfg!(windows) { std::env::current_dir().ok() } else { std::env::var_os("PWD").map(PathBuf::from) }?;
    let real = canonical(&here).ok().filter(|real| *real != here)?;
    let place = places.iter().filter(|place| real.starts_with(place)).max_by_key(|place| place.as_os_str().len())?;
    here.ancestors().find(|dir| leads_to(dir, place)).filter(|dir| dir != place).map(Path::to_path_buf)
}

/// A path in which the word for the directory of the user is replaced by what it means.
pub fn expanded(path: &str) -> PathBuf {
    let inside = HOMES.iter().find_map(|word| path.strip_prefix(word));
    inside.map_or_else(|| path.into(), |inside| shell::home().join(inside.trim_start_matches(['/', '\\'])))
}

/// Whether a path leads to a directory, maybe through a link or with letters of another case.
fn leads_to(path: &Path, dir: &Path) -> bool {
    path == dir || (!is_elsewhere(path, dir) && canonical(path).is_ok_and(|path| fsx::is_same(&path, dir)))
}

/// Whether the system would ask other computers where a path leads, although the directory is not there.
fn is_elsewhere(path: &Path, dir: &Path) -> bool {
    if cfg!(windows) {
        return path.to_string_lossy().starts_with(['\\', '/']);
    }
    // On macOS, the directories of users come from other computers here. Each question about one takes 20 ms.
    let homes = Path::new("/home");
    cfg!(target_os = "macos") && path.starts_with(homes) && canonical(homes).is_ok_and(|homes| !dir.starts_with(homes))
}

/// Whether a path begins with the name of something at the top of the file system. Most of what looks like a path in a
/// program does not, and there can be a hundred thousand of them.
fn is_at_top(path: &[u8]) -> bool {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    let first = path[1..].split(is_separator).next().unwrap_or_default();
    let names = NAMES.get_or_init(|| names_in(Path::new("/")));
    names.iter().any(|name| name.as_bytes().eq_ignore_ascii_case(first))
}

/// The names of the entries of a directory. None if it does not exist.
fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect()
}

fn is_separator(byte: &u8) -> bool {
    matches!(byte, b'/' | b'\\')
}

/// Whether no name contains a character, so that a path begins behind it.
fn is_outside(byte: &u8) -> bool {
    byte.is_ascii_control() || b"\"<>|".contains(byte)
}

/// The separator at the end of a text.
fn separator(text: &[u8]) -> &'static str {
    match text {
        [.., b'\\', b'/'] => "\\/",
        [.., b'\\', b'\\'] => "\\\\",
        [.., b'\\'] => "\\",
        _ => "/",
    }
}

/// Where a path begins, if the separators from `first` to `last` are its first ones.
fn path_start(text: &[u8], first: usize, last: usize) -> Option<usize> {
    let before = &text[..first];
    let home = HOMES.iter().find_map(|word| before.strip_suffix(word.as_bytes()));
    if let Some(before) = home.filter(|before| begins_path(before) && !before.last().is_some_and(is_separator)) {
        return Some(before.len());
    }
    let slashes = memchr_iter(b'/', &text[first..=last]).count();
    if cfg!(windows) {
        return match before {
            // This is no drive but `https://`.
            [.., a, b, b':'] if slashes == 2 && a.is_ascii_alphabetic() && b.is_ascii_alphabetic() => None,
            [.., letter, b':'] if letter.is_ascii_alphabetic() => Some(first - 2),
            _ => begins_path(before).then_some(first),
        };
    }
    // Behind a colon and two slashes is the name of a computer. A URL has a third one in front of a path.
    let is_host = slashes == 2 && before.ends_with(b":");
    (slashes > 0 && !is_host && begins_path(before)).then(|| last + 1 - separator(&text[..=last]).len())
}

/// Whether a path can begin behind this text, and not only the next part of a longer one: `/app` is not meant in
/// `http://localhost:80/app` or `/var/log/app`.
fn begins_path(before: &[u8]) -> bool {
    let is_part = |b: &u8| is_in_name(b) || b".~*#]".contains(b);
    let word = before.iter().rposition(|b| !is_part(b)).map_or(0, |other| other + 1);
    match &before[word..] {
        [] => true,
        // The option of a program, as in `-I/app/include`.
        [b'-', option @ ..] => option.iter().all(u8::is_ascii_alphabetic),
        // The end of a line in JSON or in the source of a program.
        [b'n' | b'r' | b't'] => before[..word].ends_with(b"\\"),
        // Another character in JSON. Bundlers put `\u0000` in front of modules that they have made up.
        [b'u', code @ ..] if code.len() == 4 && code.iter().all(u8::is_ascii_hexdigit) => {
            before[..word].ends_with(b"\\")
        }
        // The colour of a text for a terminal, as in `\u001b[1;32m`.
        [code @ .., b'm'] if code.iter().all(u8::is_ascii_digit) => {
            before[..word].last().is_some_and(|b| b"[;".contains(b))
        }
        // The address of a file for an editor, or for a browser.
        b"file" => before[..word].ends_with(b"://"),
        b"localhost" => before[..word].ends_with(b"file://"),
        _ => false,
    }
}

/// Whether the name of a file or directory can end at this position: `/src/shop` is not meant where a
/// file says `/src/shop-api` or `/src/shop.trees`.
fn ends_name(text: &[u8], at: usize) -> bool {
    match text.get(at) {
        Some(b'.') => !text.get(at + 1).is_some_and(is_in_name),
        Some(byte) => !is_in_name(byte),
        None => true,
    }
}

fn is_in_name(byte: &u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') || !byte.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text in which `from` is replaced by `to`.
    fn replaced(from: &str, to: &str, text: &str) -> String {
        String::from_utf8(Needles::new(Path::new(from), Path::new(to)).replace(text.as_bytes())).unwrap()
    }

    #[test]
    fn names_that_only_begin_like_that_of_the_checkout_stay() {
        let text = "/src/shop /src/shop/a /src/shop-api /src/shop.trees/x /src/shop. /src/shopping";
        let expected = "/src/shop.trees/shop-1 /src/shop.trees/shop-1/a /src/shop-api /src/shop.trees/x /src/shop.trees/shop-1. /src/shopping";
        assert_eq!(replaced("/src/shop", "/src/shop.trees/shop-1", text), expected);
    }

    #[test]
    fn a_path_that_only_ends_like_that_of_the_checkout_stays() {
        for text in [
            "http://localhost:8080/app/login",
            "http://localhost/app/login",
            "postgres://me@db:5432/app",
            "https://app/login",
            "http://localhost/#/app/login",
            "/var/log/app/x",
            "../app",
            "~/app",
            "**/app",
            "[project]/app/page.tsx",
            "/Volumes/Büro/app",
        ] {
            assert_eq!(replaced("/app", "/app-1", text), text);
        }
        let backup = "/Volumes/Backup/src/shop/db.sql";
        assert_eq!(replaced("/src/shop", "/src/shop-1", backup), backup);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_is_found_whatever_is_in_front_of_it() {
        for text in [
            "/app/x",
            "PATH=/usr/bin:/app/bin",
            "#!/app/bin/python",
            "cc -I/app/include -Wl,-rpath,/app/lib",
            "{\"dir\":\"/app\"}",
            "first line\\n/app/x",
            "path: /app/x",
            "file:///app/x",
            "sqlite:////app/shop.db",
            "$ENV{DESTDIR}/app/lib",
            "vscode://file/app/x.js:3",
            "file://localhost/app/x",
            r"\u0000/app/x.js",
            r"\u001b[1;32m/app/x",
        ] {
            assert_eq!(replaced("/app", "/app-1", text), text.replace("/app", "/app-1"));
        }
    }

    #[test]
    fn a_path_from_the_directory_of_the_user_is_found() {
        let [from, to] = ["code/shop", "code/shop-1"].map(|path| expanded(&format!("~/{path}")));
        let replaced = |text: &str| replaced(from.to_str().unwrap(), to.to_str().unwrap(), text);
        for text in ["DATA=~/code/shop/data", "\"$HOME/code/shop\"", "${env:HOME}/code/shop", "%USERPROFILE%/code/shop"]
        {
            assert_eq!(replaced(text), text.replace("shop", "shop-1"));
        }
        for text in ["~/shop", "~me/code/shop", "a~/code/shop", "/a/~/code/shop", "$DATA_HOME/code/shop"] {
            assert_eq!(replaced(text), text);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_is_found_in_every_notation() {
        let [from, to] = ["/my src/café 1/shop", "/my src/café 1/shop-1"];
        for text in [
            "/my src/café 1/shop/a",
            "file:///my%20src/caf%C3%A9%201/shop/a",
            r#"{"a":"\/my src\/caf\u00e9 1\/shop\/a"}"#,
            r"export A=/my\ src/café\ 1/shop/a",
        ] {
            assert_eq!(replaced(from, to, text), text.replace("shop", "shop-1"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_path_has_the_notation_of_the_old_one() {
        let replaced = |text: &str| replaced("/src/my shop", "/trees/my shop-1", text);
        assert_eq!(replaced("/src/my shop/a"), "/trees/my shop-1/a");
        assert_eq!(replaced("file:///src/my%20shop/a"), "file:///trees/my%20shop-1/a");
        assert_eq!(replaced(r"/src/my\ shop/a"), r"/trees/my\ shop-1/a");
        assert_eq!(replaced(r#""\/src\/my shop\/a""#), r#""\/trees\/my shop-1\/a""#);
    }

    #[test]
    fn what_leads_to_the_right_place_already_stays() {
        let from = ["/src/shop", "/src/shop/.worktrees/b"].map(PathBuf::from);
        let needles = Needles::from_all(&from, Path::new("/src/shop/.worktrees/a"));
        let text = "/src/shop/bin /src/shop/.worktrees/a/bin /src/shop/.worktrees/b/bin /src/shop-2/bin";
        let expected =
            "/src/shop/.worktrees/a/bin /src/shop/.worktrees/a/bin /src/shop/.worktrees/a/bin /src/shop-2/bin";
        assert_eq!(String::from_utf8(needles.replace(text.as_bytes())).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_through_a_link_is_found() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap();
        std::fs::create_dir_all(top.join("disk/shop")).unwrap();
        std::fs::create_dir(top.join("home")).unwrap();
        // One link to the directory in which the checkout lies, and one to the checkout itself.
        symlink(top.join("disk"), top.join("code")).unwrap();
        symlink(top.join("disk/shop"), top.join("home/shop")).unwrap();
        let needles = Needles::new(&top.join("disk/shop"), &top.join("disk/shop-1"));
        let replaced = |text: &str| {
            let text = text.replace("TOP", top.to_str().unwrap());
            String::from_utf8(needles.replace(text.as_bytes())).unwrap().replace(top.to_str().unwrap(), "TOP")
        };
        assert_eq!(replaced("TOP/code/shop/data TOP/home/shop/data"), "TOP/code/shop-1/data TOP/disk/shop-1/data");
        assert_eq!(replaced("TOP/home/code/shop TOP/other/shop"), "TOP/home/code/shop TOP/other/shop");
        // As when a used checkout has got its new path.
        std::fs::rename(top.join("disk/shop"), top.join("disk/shop-1")).unwrap();
        assert_eq!(replaced("TOP/code/shop/x"), "TOP/code/shop-1/x");
    }

    /// Texts follow each other there without anything between them.
    #[cfg(unix)]
    #[test]
    fn programs_and_databases_lead_to_the_checkout_in_every_way() {
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap();
        std::fs::create_dir_all(top.join("disk/shop")).unwrap();
        std::fs::create_dir(top.join("disk/shop-api")).unwrap();
        std::os::unix::fs::symlink(top.join("disk"), top.join("code")).unwrap();
        let needles = Needles::new(&top.join("disk/shop"), &top.join("disk/shop-1"));
        for (text, is_ours) in [
            ("calledTOP/disk/shop/assets", true),
            ("calledTOP/code/shop/assets", true),
            ("calledTOP/disk/shopcannot open", true),
            ("\tTOP/disk/shop", true),
            ("'TOP/disk/shop/1", true),
            ("calledTOP/disk/shop-api/assets", false),
            ("calledTOP/other/shop/assets", false),
        ] {
            let data = text.replace("TOP", top.to_str().unwrap());
            assert_eq!(needles.ends(data.as_bytes()).next().is_some(), is_ours, "{text}");
        }
        let at_top = Needles::new(Path::new("/app"), Path::new("/app-1"));
        for text in ["called/app/data", "called/appassets"] {
            assert_eq!(at_top.ends(text.as_bytes()).next(), Some(10), "{text}");
        }
    }

    /// Only a slash leads to such a checkout, and there is one in front of every directory in a path.
    #[cfg(unix)]
    #[test]
    fn a_path_through_a_directory_of_the_same_name_does_not_lead_to_a_checkout_directly_below_the_root() {
        // One that every system has.
        let needles = Needles::new(Path::new("/usr"), Path::new("/usr-1"));
        for (text, is_ours) in [
            ("called/usr/bin/tool", true),
            ("called/usrcannot open", true),
            ("DATA=/usr/later", true),
            ("library/alloc/usr/vec/mod.rs", false),
            ("library/alloc/usr/lib.rs", false),
            ("http://localhost/usr/login", false),
        ] {
            assert_eq!(needles.ends(text.as_bytes()).next().is_some(), is_ours, "{text}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn other_computers_are_not_asked_about_the_directories_of_their_users() {
        assert!(is_elsewhere(Path::new("/home/me/code"), Path::new("/Users/me/code")));
        let homes = canonical(Path::new("/home")).unwrap();
        assert!(!is_elsewhere(Path::new("/home/me/code"), &homes.join("me/code")));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn letters_of_another_case_lead_to_the_same_place() {
        let dir = tempfile::tempdir().unwrap();
        let top = canonical(dir.path()).unwrap();
        std::fs::create_dir_all(top.join("Code/Shop")).unwrap();
        let ignores_case = fsx::exists(&top.join("CODE/SHOP"));
        let old = top.join("code/shop").to_string_lossy().into_owned();
        let new = Needles::new(&top.join("Code/Shop"), &top.join("Code/Shop-1")).replace(old.as_bytes());
        let expected = if ignores_case { top.join("code/Shop-1").to_string_lossy().into_owned() } else { old };
        assert_eq!(String::from_utf8(new).unwrap(), expected);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_is_found_with_every_kind_of_separator() {
        let from = r"C:\my src\shop";
        for (text, elsewhere) in [
            (r"C:\my src\shop\a", r"D:\trees\shop-1\a"),
            (r"c:\my src\shop\a", r"D:\trees\shop-1\a"),
            ("C:/my src/shop/a", "D:/trees/shop-1/a"),
            ("file:///C:/my%20src/shop/a", "file:///D:/trees/shop-1/a"),
            (r#"{"a":"C:\\my src\\shop\\a"}"#, r#"{"a":"D:\\trees\\shop-1\\a"}"#),
            (r"cl /IC:\my src\shop\a", r"cl /ID:\trees\shop-1\a"),
        ] {
            assert_eq!(replaced(from, r"C:\my src\shop-1", text), text.replace("shop", "shop-1"));
            assert_eq!(replaced(from, r"D:\trees\shop-1", text), elsewhere);
        }
        assert_eq!(replaced(r"S:\code\shop", r"S:\code\shop-1", "https://code/shop"), "https://code/shop");
    }

    #[cfg(windows)]
    #[test]
    fn programs_can_contain_a_small_letter_for_the_drive() {
        let needles = Needles::new(Path::new(r"C:\src\shop"), Path::new(r"C:\src\shop-1"));
        assert_eq!(needles.ends(br"calledc:\src\shop\assets").collect::<Vec<_>>(), [17]);
    }
}
