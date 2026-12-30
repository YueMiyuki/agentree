//! Knows the formats of programs, libraries and object files, as far as it matters for paths in them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

/// Between sections that follow each other there can be this many bytes, so that the next one begins at a round number.
const PADDING: u64 = 16;
/// The section in which Rust's compiler describes a library to itself. It names all source files.
const DESCRIPTION: &[u8] = b".rustc";
/// A class of Java begins like a file for macOS with several programs, but has its version in place of their number. That
/// is at least this one.
const JAVA: u8 = 45;

/// Whether a file that begins like this is a program, a library or an object file.
pub fn is_compiled(head: &[u8]) -> bool {
    match head {
        // Linux. The memory of a program that has crashed is written in the same format, and can be very large.
        [0x7f, b'E', b'L', b'F', ..] => number(head, 16, 2) != 4,
        // macOS, for processors with 64 or 32 bits, and for several ones
        [0xcf | 0xce, 0xfa, 0xed, 0xfe, ..] | [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, ..JAVA, ..] => true,
        // Windows, and its object files
        [b'M', b'Z', ..] | [0x64, 0x86 | 0xaa, ..] | [0x4c, 1, ..] | [0, 0, 0xff, 0xff, ..] => true,
        // Static libraries, and WebAssembly
        _ => head.starts_with(b"!<arch>\n") || head.starts_with(b"\0asm"),
    }
}

/// Where the programs are in a file. One for macOS can have several, each for another processor.
pub fn programs(file: &mut File) -> io::Result<Vec<Range<u64>>> {
    let all = 0..file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    let mut head = Vec::new();
    file.by_ref().take(8 + 20 * u64::from(JAVA)).read_to_end(&mut head)?;
    let [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, count @ ..JAVA, table @ ..] = &head[..] else {
        return Ok(vec![all]);
    };
    let table = table.as_chunks::<20>().0.iter().take((*count).into());
    // Only here, numbers have their largest part first.
    let number = |part: &[u8]| part.iter().fold(0, |number, byte| (number << 8) | u64::from(*byte));
    let places = table.map(|program| (number(&program[8..12]), number(&program[12..16])));
    Ok(places.map(|(start, size)| start.min(all.end)..(start + size).min(all.end)).collect())
}

/// The parts of a program, library or object file that are in memory when it runs. The others are for debuggers and
/// linkers, and name the directories of all sources. `place` is where it is in the file. If it has a format that we do
/// not read, all of it counts.
///
/// A library for macOS also says what its own path is. That counts if programs `are_linked` against it, because they
/// look for it there. Nobody reads it in one that is loaded by its path.
pub fn loaded(file: &mut File, place: Range<u64>, are_linked: bool) -> io::Result<Vec<Range<u64>>> {
    let mut parts = sections(file, &place, are_linked)?;
    // Object files can have thousands of sections.
    parts.sort_unstable_by_key(|part| part.start);
    parts.dedup_by(|next, last| {
        let follows = next.start <= last.end + PADDING;
        if follows {
            last.end = last.end.max(next.end);
        }
        follows
    });
    Ok(if parts.is_empty() { vec![place] } else { parts })
}

fn sections(file: &mut File, place: &Range<u64>, are_linked: bool) -> io::Result<Vec<Range<u64>>> {
    let within = |at: u64| place.start.saturating_add(at).min(place.end);
    let mut read = |at: u64, len: u64| {
        let mut data = Vec::new();
        file.seek(SeekFrom::Start(within(at)))?;
        file.by_ref().take(len.min(place.end - within(at))).read_to_end(&mut data)?;
        Ok::<_, io::Error>(data)
    };
    let head = read(0, 64)?;
    // Where each section begins, and its length.
    let mut found: Vec<(u64, u64)> = Vec::new();
    match head[..] {
        // Linux. The table of sections has numbers of 4 or 8 bytes.
        [0x7f, b'E', b'L', b'F', class @ 1..=2, 1, ..] => {
            let (word, size) = if class == 1 { (4, 40) } else { (8, 64) };
            let (table, count) = (number(&head, 24 + 2 * word, word), number(&head, 36 + 3 * word, 2));
            for section in read(table, count * size as u64)?.chunks_exact(size) {
                let is_loaded = number(section, 8, word) & 2 != 0;
                // This kind has only a size.
                let is_empty = number(section, 4, 4) == 8;
                if is_loaded && !is_empty {
                    found.push((number(section, 8 + 2 * word, word), number(section, 8 + 3 * word, word)));
                }
            }
        }
        // macOS. A list of commands for the system names libraries and describes sections.
        [0xcf, 0xfa, 0xed, 0xfe, ..] => {
            let commands = read(32, number(&head, 20, 4))?;
            let (mut at, mut rest) = (32, &commands[..]);
            while let Some((command, others)) = rest.split_at_checked(number(rest, 4, 4) as usize)
                && !command.is_empty()
            {
                let (kind, len) = (number(command, 0, 4), command.len() as u64);
                let is_own_path = kind == 0xd;
                if !is_own_path || are_linked {
                    found.push((at, len));
                }
                at += len;
                let is_segment = kind == 0x19;
                for section in command.get(72..).filter(|_| is_segment).unwrap_or_default().as_chunks::<80>().0 {
                    let start = number(section, 48, 4);
                    let is_for_tools = section.starts_with(DESCRIPTION) || section[16..].starts_with(b"__DWARF");
                    // Without a place in the file, it has only a size.
                    if start > 0 && !is_for_tools {
                        found.push((start, number(section, 40, 8)));
                    }
                }
                rest = others;
            }
        }
        // Windows, and its object files for three processors. In front of a program is one for DOS.
        [b'M', b'Z', ..] | [0x64, 0x86 | 0xaa, ..] | [0x4c, 1, ..] => {
            let start = if head.starts_with(b"MZ") { number(&head, 60, 4) + 4 } else { 0 };
            let header = read(start, 20)?;
            let table = read(start + 20 + number(&header, 16, 2), 40 * number(&header, 2, 2))?;
            for section in table.as_chunks::<40>().0 {
                let is_discardable = number(section, 36, 4) & 0x0200_0000 != 0;
                if !is_discardable && !section.starts_with(DESCRIPTION) {
                    found.push((number(section, 20, 4), number(section, 16, 4)));
                }
            }
        }
        // WebAssembly. In front of each section is its kind, which is 0 if it is for tools, and its length.
        [0, b'a', b's', b'm', ..] => {
            let mut at = 8;
            while let Some((kind, rest)) = read(at, 6)?.split_first() {
                // Each byte has seven bits of the number. The last one is less than 128.
                let len = rest.iter().take_while(|byte| **byte >= 128).count() + 1;
                let size = rest.iter().take(len).rev().fold(0, |size, byte| (size << 7) | u64::from(byte & 127));
                if size == 0 {
                    // No section is empty. A damaged file can go on like this for a long time.
                    break;
                }
                at += 1 + len as u64;
                if *kind != 0 {
                    found.push((at, size));
                }
                at += size;
            }
        }
        _ => {}
    }
    Ok(found.into_iter().map(|(at, len)| within(at)..within(at.saturating_add(len))).collect())
}

/// A number with its smallest part first. Zero if it is not there.
fn number(data: &[u8], at: usize, len: usize) -> u64 {
    let bytes = data.get(at..at + len).unwrap_or_default();
    bytes.iter().rev().fold(0, |number, byte| (number << 8) | u64::from(*byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts numbers into a file, given as place, length and value.
    fn with_numbers(size: usize, magic: &[u8], numbers: &[(usize, usize, u64)]) -> Vec<u8> {
        let mut data = vec![0; size];
        data[..magic.len()].copy_from_slice(magic);
        for (at, len, value) in numbers {
            data[*at..at + len].copy_from_slice(&value.to_le_bytes()[..*len]);
        }
        data
    }

    /// Where the parts begin and end.
    fn loaded_in(data: &[u8], start: u64) -> Vec<(u64, u64)> {
        let mut file = tempfile::tempfile().unwrap();
        io::Write::write_all(&mut file, data).unwrap();
        let parts = loaded(&mut file, start..data.len() as u64, false).unwrap();
        parts.into_iter().map(|part| (part.start, part.end)).collect()
    }

    /// The first section is loaded, the second is for debuggers, and the third only has a size.
    #[test]
    fn sections_of_linux_are_told_apart_by_a_flag() {
        let sections = [(64, 2, 1), (128, 0, 1), (192, 2, 8)];
        let mut numbers = vec![(40, 8, 64), (60, 2, 3)];
        for (at, flags, kind) in sections {
            numbers.extend([(at + 4, 4, kind), (at + 8, 8, flags), (at + 24, 8, 300 + at as u64), (at + 32, 8, 10)]);
        }
        let data = with_numbers(1000, b"\x7fELF\x02\x01", &numbers);
        assert_eq!(loaded_in(&data, 0), [(364, 374)]);
        // In a static library, something is in front of it.
        assert_eq!(loaded_in(&[vec![0; 100], data].concat(), 100), [(464, 474)]);
    }

    #[test]
    fn programs_for_32_bits_are_understood() {
        let numbers = [(32, 4, 64), (48, 2, 1), (68, 4, 1), (72, 4, 2), (80, 4, 300), (84, 4, 10)];
        assert_eq!(loaded_in(&with_numbers(1000, b"\x7fELF\x01\x01", &numbers), 0), [(300, 310)]);
    }

    /// As on Linux, but the sections for debuggers and for Rust's compiler have names, and the one with only a size has no
    /// place. In front of them is what a library calls itself.
    #[test]
    fn sections_of_macos_are_told_apart_by_their_names() {
        let mut numbers = vec![(20, 4, 32 + 72 + 320), (32, 4, 0xd), (36, 4, 32), (64, 4, 0x19), (68, 4, 72 + 320)];
        for (section, place) in [(136, 600), (216, 700), (296, 0), (376, 800)] {
            numbers.extend([(section + 40, 8, 10), (section + 48, 4, place)]);
        }
        let mut data = with_numbers(1000, b"\xcf\xfa\xed\xfe", &numbers);
        data[232..239].copy_from_slice(b"__DWARF");
        data[376..382].copy_from_slice(b".rustc");
        assert_eq!(loaded_in(&data, 0), [(64, 456), (600, 610)]);
        let mut file = tempfile::tempfile().unwrap();
        io::Write::write_all(&mut file, &data).unwrap();
        assert_eq!(loaded(&mut file, 0..1000, true).unwrap(), [32..456, 600..610]);
    }

    /// The first section is loaded, the second is for debuggers, and the third for Rust's compiler.
    #[test]
    fn sections_of_windows_are_told_apart_by_a_flag_or_their_name() {
        // An object file begins with a header. In a program, there is something in front of it and behind it.
        for (magic, header, more) in [(&b"\x64\x86"[..], 0, 0), (b"MZ", 104, 240)] {
            let mut numbers = vec![(60, 4, 100), (header + 2, 2, 3), (header + 16, 2, more as u64)];
            let table = header + 20 + more;
            for (section, place, flags) in [(table, 600, 0), (table + 40, 700, 0x4210_0040), (table + 80, 800, 0)] {
                numbers.extend([(section + 16, 4, 10), (section + 20, 4, place), (section + 36, 4, flags)]);
            }
            let mut data = with_numbers(1000, magic, &numbers);
            data[table + 80..table + 86].copy_from_slice(b".rustc");
            assert_eq!(loaded_in(&data, 0), [(600, 610)]);
        }
    }

    #[test]
    fn sections_of_webassembly_are_told_apart_by_their_kind() {
        let data = [b"\0asm\x01\0\0\0", &[0, 3][..], b"abc", &[11, 0x82, 1], &[b'x'; 130]].concat();
        assert_eq!(loaded_in(&data, 0), [(16, 146)]);
    }

    #[test]
    fn all_counts_in_a_program_that_we_cannot_read() {
        assert_eq!(loaded_in(&with_numbers(64, b"\x7fELF\x02\x01", &[]), 0), [(0, 64)]);
        assert_eq!(loaded_in(b"MZ and more", 0), [(0, 11)]);
        // The table of sections would be far behind the end of the file.
        assert_eq!(loaded_in(&with_numbers(64, b"\x7fELF\x02\x01", &[(40, 8, u64::MAX), (60, 2, 3)]), 0), [(0, 64)]);
    }
}
