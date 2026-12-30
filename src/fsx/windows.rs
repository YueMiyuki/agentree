//! Windows implementation of the file-system primitives.

use super::{Item, Kind, Meta};
use crate::path::normalize;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileTypeExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::SystemTime;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_LOCK_VIOLATION, ERROR_NO_MORE_FILES, ERROR_SHARING_VIOLATION,
    GENERIC_WRITE, NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_BOTH_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO,
    FILE_WRITE_ATTRIBUTES, FileAttributeTagInfo, FileBasicInfo, FileIdBothDirectoryInfo, FileIdInfo, FileStandardInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const TAG_SYMLINK: u32 = 0xA000_000C;

/// Nanoseconds since 1970 from 100-nanosecond steps since 1601.
fn nanos(ticks: i64) -> i128 {
    (i128::from(ticks) - 116_444_736_000_000_000) * 100
}

fn kind_of(attributes: u32, tag: u32) -> Kind {
    // Other tags mark compressed, deduplicated or cloud files, which behave like normal ones.
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && matches!(tag, TAG_MOUNT_POINT | TAG_SYMLINK) {
        Kind::Link
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Dir
    } else {
        Kind::File
    }
}

/// A path in which no name has a special meaning. Otherwise `nul` is a device in every directory, also where Git Bash has
/// made a file for `> nul`, and names lose a dot or a space at their end.
pub fn literal(path: &Path) -> PathBuf {
    let drive = path.components().next().filter(|_| path.is_absolute());
    // Paths on a share know no devices. Names that end with a dot or a space are out of reach there.
    if !matches!(drive, Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_))) {
        return path.to_path_buf();
    }
    // In the result, slashes and dots are parts of names as well.
    [OsStr::new(r"\\?\"), normalize(path).as_os_str()].into_iter().collect::<OsString>().into()
}

/// Opens a file, directory or link itself, without needing the right to read contents.
fn open(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(literal(path))
}

/// Asks for one of the fixed-size information structures of an open file.
fn query<T: Default>(file: &File, class: i32) -> io::Result<T> {
    let mut info = T::default();
    let size = u32::try_from(size_of::<T>()).map_err(io::Error::other)?;
    // SAFETY: the handle is open, and `info` is a plain structure of the size we pass.
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), class, (&raw mut info).cast(), size) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(info) }
}

/// Reads a directory in large pieces, with everything we want to know about each entry.
pub fn list(dir: &Path) -> io::Result<Vec<Item>> {
    // Like everywhere else, a link to a directory lists what is in that one.
    let mut options = OpenOptions::new();
    let handle =
        options.access_mode(FILE_LIST_DIRECTORY).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(literal(dir))?;
    let mut items = Vec::new();
    // The entries need 8-byte alignment.
    let mut buffer = vec![0_u64; 8192];
    let size = u32::try_from(buffer.len() * 8).map_err(io::Error::other)?;
    loop {
        // SAFETY: the handle is open for listing, and the buffer has the size we pass.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                size,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(items) } else { Err(error) };
        }
        let mut at = buffer.as_ptr().cast::<u8>();
        loop {
            // SAFETY: the system has filled the buffer with a chain of entries. `at` starts at the first and
            // moves by the distance each entry gives, so it always points to a complete entry.
            let (entry, name) = unsafe {
                let entry = &*at.cast::<FILE_ID_BOTH_DIR_INFO>();
                let name = (&raw const entry.FileName).cast::<u16>();
                (entry, std::slice::from_raw_parts(name, entry.FileNameLength as usize / 2))
            };
            if name != [u16::from(b'.')] && name != [u16::from(b'.'); 2] {
                items.push(Item {
                    name: OsString::from_wide(name),
                    meta: Meta {
                        kind: kind_of(entry.FileAttributes, entry.EaSize),
                        size: entry.EndOfFile.cast_unsigned(),
                        mtime: nanos(entry.LastWriteTime),
                        ctime: nanos(entry.CreationTime.max(entry.LastWriteTime)),
                        latest: nanos(entry.ChangeTime.max(entry.CreationTime).max(entry.LastWriteTime)),
                        mode: entry.FileAttributes & FILE_ATTRIBUTE_READONLY,
                        links: 1,
                    },
                });
            }
            if entry.NextEntryOffset == 0 {
                break;
            }
            // SAFETY: see above; a non-zero distance leads to the next entry in the same buffer.
            at = unsafe { at.add(entry.NextEntryOffset as usize) };
        }
    }
}

pub fn meta(path: &Path) -> io::Result<Meta> {
    let file = open(path, FILE_READ_ATTRIBUTES)?;
    let basic: FILE_BASIC_INFO = query(&file, FileBasicInfo)?;
    let standard: FILE_STANDARD_INFO = query(&file, FileStandardInfo)?;
    let tag: FILE_ATTRIBUTE_TAG_INFO = query(&file, FileAttributeTagInfo).unwrap_or_default();
    Ok(Meta {
        kind: kind_of(basic.FileAttributes, tag.ReparseTag),
        size: standard.EndOfFile.cast_unsigned(),
        mtime: nanos(basic.LastWriteTime),
        ctime: nanos(basic.CreationTime.max(basic.LastWriteTime)),
        latest: nanos(basic.ChangeTime.max(basic.CreationTime).max(basic.LastWriteTime)),
        mode: basic.FileAttributes & FILE_ATTRIBUTE_READONLY,
        links: u64::from(standard.NumberOfLinks),
    })
}

/// What is true now of something that was in the list of its directory. NTFS keeps a copy of the times there, which can be
/// behind: that of a directory in which something was made or deleted, and that of a file with another change than of its
/// contents.
pub fn current(path: &Path, listed: &Meta) -> Meta {
    meta(path).unwrap_or(*listed)
}

/// What the letter of a network drive stands for, such as `\\server\share`.
pub fn share(letter: char) -> Option<String> {
    let name = [u16::try_from(letter).ok()?, b':'.into(), 0];
    let mut text = [0; 1024];
    let mut length = 1024;
    // SAFETY: the name ends with a zero, and the buffer has the length that we pass.
    let error = unsafe { WNetGetConnectionW(name.as_ptr(), text.as_mut_ptr(), &raw mut length) };
    let end = text.iter().position(|unit| *unit == 0)?;
    (error == NO_ERROR).then(|| String::from_utf16_lossy(&text[..end]))
}

/// Tells apart all files and directories that exist at the same time.
pub fn identity(path: &Path) -> Option<(u64, u128)> {
    let file = open(path, FILE_READ_ATTRIBUTES).ok()?;
    let long = query(&file, FileIdInfo).ok();
    // Zero means that there are no numbers, or on FAT32 the top directory, which is in no other one.
    let is_known = |(_, number): &(u64, u128)| *number != 0 || path.parent().is_none();
    long.map(|info: FILE_ID_INFO| (info.VolumeSerialNumber, u128::from_ne_bytes(info.FileId.Identifier)))
        .or_else(|| short_identity(&file).filter(is_known))
}

/// The same for volumes such as those with exFAT, where numbers are shorter.
fn short_identity(file: &File) -> Option<(u64, u128)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open, and `info` is the structure that the function fills.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) };
    let number = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    (ok != 0).then(|| (info.dwVolumeSerialNumber.into(), number.into()))
}

/// How many names a file has, which is not in the list of its directory.
pub fn names(file: &Path, _meta: &Meta) -> u64 {
    meta(file).map_or(1, |meta| meta.links)
}

/// Mounted volumes appear as links here, so a walk never leaves its volume.
pub fn device(_path: &Path) -> u64 {
    0
}

pub fn copy_threads() -> usize {
    crate::par::io_threads()
}

pub fn clone_tree(_from: &Path, _to: &Path) -> bool {
    false
}

/// `CopyFileEx` shares blocks by itself where the volume can.
pub fn can_clone(_sample: &Path, _probe: &Path) -> bool {
    false
}

pub fn copy_file(from: &Path, to: &Path, _meta: &Meta, _clones: bool) -> io::Result<()> {
    // Keeps attributes and the modification time.
    fs::copy(literal(from), literal(to)).map(drop)
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(literal(from), literal(to))
}

/// Recreates the link `like` with another target.
pub fn make_link(target: &Path, like: &Path, link: &Path) -> io::Result<()> {
    if fs::symlink_metadata(like)?.file_type().is_symlink_file() {
        // Links need a privilege that only administrators and developer mode have.
        return std::os::windows::fs::symlink_file(target, link)
            .or_else(|_| fs::copy(like.parent().unwrap_or(like).join(target), link).map(drop));
    }
    if target.is_absolute() {
        return make_dir_link(target, link);
    }
    std::os::windows::fs::symlink_dir(target, link)
        .or_else(|_| make_dir_link(&crate::path::normalize(&link.parent().unwrap_or(link).join(target)), link))
}

/// Makes a file appear in a second place. Without the privilege to make links it gets a second name.
pub fn make_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link).or_else(|_| fs::hard_link(target, link))
}

/// Makes a junction: a link to a directory that needs no privilege.
pub fn make_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    let wide = |text: &OsStr| text.encode_wide().collect::<Vec<u16>>();
    // Nothing resolves the target later, so a slash would be a part of a name in there.
    let printed = wide(normalize(target).as_os_str());
    let mut substitute = wide(OsStr::new(r"\??\"));
    substitute.extend_from_slice(&printed);
    let short = |n: usize| u16::try_from(n).map_err(|_| io::Error::from(io::ErrorKind::InvalidFilename));

    // REPARSE_DATA_BUFFER for a mount point: header, four offsets and lengths, then both names.
    let names = (substitute.len() + 1 + printed.len() + 1) * 2;
    let mut data: Vec<u16> = Vec::with_capacity(8 + names / 2);
    data.extend([(TAG_MOUNT_POINT & 0xFFFF) as u16, (TAG_MOUNT_POINT >> 16) as u16, short(names + 8)?, 0]);
    data.extend([0, short(substitute.len() * 2)?, short((substitute.len() + 1) * 2)?, short(printed.len() * 2)?]);
    data.extend(substitute);
    data.push(0);
    data.extend(printed);
    data.push(0);

    fs::create_dir(link)?;
    let result = open(link, GENERIC_WRITE).and_then(|dir| {
        let mut returned = 0;
        let size = u32::try_from(data.len() * 2).map_err(io::Error::other)?;
        // SAFETY: the handle is open, `data` has the size we pass, and no output buffer is used.
        let ok = unsafe {
            DeviceIoControl(
                dir.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                data.as_ptr().cast(),
                size,
                std::ptr::null_mut(),
                0,
                &raw mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    });
    if result.is_err() {
        let _ = fs::remove_dir(link);
    }
    result
}

/// `mode` is not zero if the file is read-only.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    let mut permissions = fs::metadata(literal(path))?.permissions();
    permissions.set_readonly(mode != 0);
    fs::set_permissions(literal(path), permissions)
}

pub fn finish_dir(dir: &Path, meta: &Meta) -> io::Result<()> {
    set_mtime(dir, meta.mtime)
}

fn set_time(path: &Path, time: SystemTime) -> io::Result<()> {
    open(path, FILE_WRITE_ATTRIBUTES)?.set_times(FileTimes::new().set_modified(time))
}

/// Sets the modification time to now.
pub fn touch(path: &Path) -> io::Result<()> {
    set_time(path, SystemTime::now())
}

/// Sets the modification time, in nanoseconds since 1970.
pub fn set_mtime(path: &Path, nanos: i128) -> io::Result<()> {
    set_time(path, super::system_time(nanos))
}

pub fn remove_leaf(path: &Path, kind: Kind) -> io::Result<()> {
    match (kind, fs::remove_file(literal(path))) {
        // A junction or a link to a directory is removed like an empty directory.
        (Kind::Link, Err(_)) => fs::remove_dir(literal(path)),
        (_, result) => result,
    }
}

/// Best effort: clears the read-only attribute.
pub fn make_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(literal(path))
        && meta.permissions().readonly()
    {
        let mut permissions = meta.permissions();
        #[expect(clippy::permissions_set_readonly_false, reason = "clears an attribute, there are no mode bits")]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(literal(path), permissions);
    }
}

/// Whether an operation may work in a moment, when a virus scanner or indexer has closed the file.
pub fn is_busy(error: &io::Error) -> bool {
    let busy = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_DIR_NOT_EMPTY];
    error.raw_os_error().is_some_and(|code| busy.contains(&code.cast_unsigned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_numbers_tell_files_apart_as_well() {
        let dir = tempfile::tempdir().unwrap();
        let number = |name: &str| {
            let path = dir.path().join(name);
            fs::write(&path, "").unwrap();
            short_identity(&open(&path, FILE_READ_ATTRIBUTES).unwrap()).unwrap()
        };
        let (a, b) = (number("a"), number("b"));
        assert_eq!(number("a"), a);
        assert_ne!(a, b);
    }
}
