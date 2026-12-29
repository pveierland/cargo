//! Inspect ELF debug strings and compressed sections, including ELF members of ordinary ar
//! archives. Raw bytes have already been checked during artifact hashing.
//! Never extract filenames or follow references out of the artifact.

use std::fs::File;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::FileExt as _;

use anyhow::{Context as _, ensure};

use super::{ArtifactScanner, scan_artifact};
use crate::CargoResult;
use crate::shared_storage::archive;

const MAX_MEMBERS: usize = 4096;
const MAX_TABLES: u64 = 32 << 20;
const MAX_ARCHIVE_TABLES: u64 = 256 << 20;
const MAX_PAYLOAD: u64 = 256 << 20;
const MIN_STREAM_CHARGE: u64 = 4096;

struct Budget {
    tables: u64,
    payload: u64,
}

enum Inspect<'a> {
    Compressed(&'a ArtifactScanner),
    DebugStrings(&'a mut Option<(u64, u64)>),
}

#[derive(Clone, Copy)]
struct Region<'a> {
    file: &'a File,
    start: u64,
    len: u64,
}

impl Region<'_> {
    fn slice(self, offset: u64, len: u64) -> CargoResult<Self> {
        ensure!(
            offset <= self.len && len <= self.len - offset,
            "invalid artifact range"
        );
        Ok(Self {
            file: self.file,
            start: self.start + offset,
            len,
        })
    }

    fn read(self, offset: u64, buf: &mut [u8]) -> CargoResult<()> {
        let part = self.slice(offset, buf.len() as u64)?;
        part.file.read_exact_at(buf, part.start)?;
        Ok(())
    }

    fn table(self, budget: &mut Budget) -> CargoResult<Vec<u8>> {
        budget.tables = budget
            .tables
            .checked_sub(self.len)
            .context("oversized ELF tables")?;
        let mut bytes = vec![0; self.len as usize];
        self.read(0, &mut bytes)?;
        Ok(bytes)
    }

    fn inflate(
        self,
        header: u64,
        size: u64,
        budget: &mut Budget,
        scanner: &ArtifactScanner,
    ) -> CargoResult<bool> {
        // Multiple rows can reference the same compressed bytes, including
        // long streams of empty blocks. Bound both bytes read and bytes
        // produced, and charge for starting a decoder even for empty data.
        budget.payload = budget
            .payload
            .checked_sub(size.max(self.len).max(MIN_STREAM_CHARGE))
            .context("ELF payload budget exhausted")?;
        let data = self.slice(
            header,
            self.len.checked_sub(header).context("short ELF section")?,
        )?;
        let mut file = data.file;
        file.seek(SeekFrom::Start(data.start))?;
        let reader = BufReader::new(file.take(data.len));
        let mut zlib = flate2::bufread::ZlibDecoder::new(reader);
        if !scan_artifact((&mut zlib).take(size + 1), scanner, None)? {
            return Ok(false);
        }
        Ok(zlib.total_out() == size && zlib.total_in() == data.len)
    }

    fn elf(self, budget: &mut Budget, mut inspect: Inspect<'_>) -> CargoResult<bool> {
        if self.len < 4 {
            return Ok(true);
        }
        let mut header = [0; 64];
        let n = self.len.min(64) as usize;
        self.read(0, &mut header[..n])?;
        if &header[..4] != b"\x7fELF" {
            return Ok(true);
        }
        let (word, offset, entry, count, strings, stride, data, chdr) = match header[4] {
            1 if n >= 52 => (4, 32, 46, 48, 50, 40, 16, 12),
            2 if n >= 64 => (8, 40, 58, 60, 62, 64, 24, 24),
            _ => return Ok(false),
        };
        ensure!(matches!(header[5], 1 | 2), "unknown ELF byte order");
        // Offsets below are constant for the given class. The section table
        // is divided only into complete, fixed-size entries of that class.
        let field = |bytes: &[u8], at: usize, width: usize| {
            let value = &bytes[at..at + width];
            let fold = |n, &b| (n << 8) | u64::from(b);
            if header[5] == 1 {
                value.iter().rev().fold(0_u64, fold)
            } else {
                value.iter().fold(0_u64, fold)
            }
        };
        let start = field(&header, offset, word);
        let rows = field(&header, count, 2);
        if start == 0 {
            return Ok(rows == 0);
        }
        // Extended numbering is uncommon in Cargo outputs. Decline it.
        let index = field(&header, strings, 2);
        if index >= rows || field(&header, entry, 2) != stride as u64 {
            return Ok(false);
        }
        let table = self.slice(start, rows * stride as u64)?.table(budget)?;
        let region = |row: &[u8]| self.slice(field(row, data, word), field(row, data + word, word));
        let names = if index == 0 {
            vec![]
        } else {
            let row = &table[index as usize * stride..];
            // Compressed section names require a separate name decoder.
            if field(row, 8, word) & 0x800 != 0 {
                return Ok(false);
            }
            region(row)?.table(budget)?
        };
        for row in table.chunks_exact(stride).skip(1) {
            let scanner = match &mut inspect {
                Inspect::Compressed(scanner) => *scanner,
                Inspect::DebugStrings(strings) => {
                    let name = names
                        .get(field(row, 0, 4) as usize..)
                        .context("bad ELF section name")?;
                    if name.starts_with(b".debug_str\0") {
                        ensure!(
                            strings.is_none() && field(row, 8, word) & 0x800 == 0,
                            "unsupported debug strings"
                        );
                        let section = region(row)?;
                        **strings = Some((section.start, section.len));
                    }
                    continue;
                }
            };
            if field(row, 8, word) & 0x800 != 0 {
                // SHF_COMPRESSED, ELFCOMPRESS_ZLIB. Unknown compression
                // must not be interpreted as an ordinary clean section.
                let section = region(row)?;
                let mut ch = [0; 24];
                section.read(0, &mut ch[..chdr])?;
                if field(&ch, 0, 4) != 1
                    || !section.inflate(chdr as u64, field(&ch, word, word), budget, scanner)?
                {
                    return Ok(false);
                }
            } else if !names.is_empty() {
                let name = names
                    .get(field(row, 0, 4) as usize..)
                    .context("bad ELF section name")?;
                // GNU .zdebug_* uses an eight-byte big-endian size, even
                // in a little-endian or 32-bit object.
                if name.starts_with(b".zdebug_") {
                    let section = region(row)?;
                    let mut ch = [0; 12];
                    section.read(0, &mut ch)?;
                    let size = u64::from_be_bytes(ch[4..].try_into()?);
                    if !ch.starts_with(b"ZLIB") || !section.inflate(12, size, budget, scanner)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

/// Only debug strings carry GNU split DWARF references in the supported
/// rustc output. An arbitrary program literal in .rodata is not one.
pub(super) fn debug_strings(mut file: File) -> CargoResult<std::io::Take<File>> {
    let root = Region {
        file: &file,
        start: 0,
        len: file.metadata()?.len(),
    };
    let mut budget = Budget {
        tables: MAX_TABLES,
        payload: 0,
    };
    let mut strings = None;
    ensure!(
        root.elf(&mut budget, Inspect::DebugStrings(&mut strings))?,
        "unsupported ELF"
    );
    let (offset, length) = strings.context("missing debug strings")?;
    file.seek(SeekFrom::Start(offset))?;
    Ok(file.take(length))
}

pub(super) fn clean(file: &File, scanner: &ArtifactScanner) -> CargoResult<bool> {
    inspect(file, scanner).inspect_err(|error| {
        tracing::debug!(%error, "cannot verify artifact for embedded paths");
    })
}

fn inspect(file: &File, scanner: &ArtifactScanner) -> CargoResult<bool> {
    let root = Region {
        file,
        start: 0,
        len: file.metadata()?.len(),
    };
    let mut budget = Budget {
        tables: MAX_TABLES,
        payload: MAX_PAYLOAD,
    };
    let mut magic = [0; 8];
    if root.len >= 8 {
        root.read(0, &mut magic)?;
    }
    if &magic != b"!<arch>\n" {
        return if &magic == b"!<thin>\n" {
            Ok(false)
        } else {
            root.elf(&mut budget, Inspect::Compressed(scanner))
        };
    }
    // Each rlib member has its own ELF tables, often including thousands
    // of mangled symbol names in the section-name table. Limit memory per
    // object and charge every table read to the archive, including overlaps.
    let tables = root.len.clamp(MAX_TABLES, MAX_ARCHIVE_TABLES);
    archive_clean(root, scanner, tables, MAX_PAYLOAD)
}

fn archive_clean(
    root: Region<'_>,
    scanner: &ArtifactScanner,
    mut tables: u64,
    mut payload: u64,
) -> CargoResult<bool> {
    let mut cursor = 8;
    for _ in 0..MAX_MEMBERS {
        if cursor == root.len {
            return Ok(true);
        }
        let mut header = [0; 60];
        root.read(cursor, &mut header)?;
        cursor += 60;
        let len = archive::member_size(&header).context("invalid ar member")? as u64;
        let mut member = root.slice(cursor, len)?;
        if header.starts_with(b"#1/") {
            let skip: u64 = std::str::from_utf8(&header[3..16])?.trim_end().parse()?;
            ensure!(skip <= len, "invalid ar extended name");
            member = member.slice(skip, len - skip)?;
        }
        let allowance = tables.min(MAX_TABLES);
        let mut budget = Budget {
            tables: allowance,
            payload,
        };
        if !member.elf(&mut budget, Inspect::Compressed(scanner))? {
            return Ok(false);
        }
        tables -= allowance - budget.tables;
        payload = budget.payload;
        cursor += len + len % 2;
    }
    ensure!(cursor == root.len, "ar member budget exhausted");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_storage::build_cache::artifact_digest;
    use crate::shared_storage::keys::ContentHash;
    use flate2::write::ZlibEncoder;
    use std::fs;
    use std::io::Write as _;
    use std::path::PathBuf;

    /// An ELF64 object with a null section, string table and a compressed
    /// section. Place the marker across a decompressor read boundary.
    fn object(path: &[u8], gnu: bool) -> Vec<u8> {
        let mut data = vec![0; 65_533];
        data.extend_from_slice(path);
        let mut stream = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        stream.write_all(&data).unwrap();
        let mut payload = Vec::new();
        if gnu {
            payload.extend_from_slice(b"ZLIB");
            payload.extend_from_slice(&(data.len() as u64).to_be_bytes());
        } else {
            payload.extend_from_slice(&1_u64.to_le_bytes());
            payload.extend_from_slice(&(data.len() as u64).to_le_bytes());
            payload.extend_from_slice(&1_u64.to_le_bytes());
        }
        payload.extend_from_slice(&stream.finish().unwrap());
        let mut elf = vec![0; 256];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[40] = 64;
        elf[58] = 64;
        elf[60] = 3;
        elf[62] = 1;
        elf[132] = 3;
        elf[152..160].copy_from_slice(&256_u64.to_le_bytes());
        elf[160] = 16;
        elf[192] = 1;
        elf[196] = 1;
        if !gnu {
            elf[201] = 8;
        }
        elf[216..224].copy_from_slice(&272_u64.to_le_bytes());
        elf[224..232].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        elf.extend_from_slice(b"\0.zdebug_line\0\0\0");
        if !gnu {
            elf[257..270].copy_from_slice(b".debug_line\0\0");
        }
        elf.extend_from_slice(&payload);
        elf
    }

    #[test]
    fn tiny_streams_still_charge_decoder_startup() -> CargoResult<()> {
        let mut file = tempfile::tempfile()?;
        let stream = ZlibEncoder::new(Vec::new(), flate2::Compression::default()).finish()?;
        file.write_all(&stream)?;
        let section = Region {
            file: &file,
            start: 0,
            len: stream.len() as u64,
        };
        let scanner = ArtifactScanner::physical(&[PathBuf::from("/private/fixture")]);
        let mut budget = Budget {
            tables: 0,
            payload: MIN_STREAM_CHARGE,
        };
        assert!(section.inflate(0, 0, &mut budget, &scanner)?);
        assert_eq!(budget.payload, 0);
        assert!(section.inflate(0, 0, &mut budget, &scanner).is_err());
        Ok(())
    }

    #[test]
    fn overlapping_empty_streams_charge_compressed_input() -> CargoResult<()> {
        // A valid zlib stream of empty uncompressed DEFLATE blocks.
        let mut member = object(b"", false);
        member.truncate(296);
        member[280..288].fill(0);
        member.extend_from_slice(&[0x78, 0x01]);
        for _ in 0..1024 {
            member.extend_from_slice(&[0, 0, 0, 255, 255]);
        }
        member.extend_from_slice(&[1, 0, 0, 255, 255, 0, 0, 0, 1]);
        let charge = member.len() as u64 - 272;
        member[224..232].copy_from_slice(&charge.to_le_bytes());
        // Repeat the section row, leaving both offsets on one payload.
        member[60] = 4;
        member[152..160].copy_from_slice(&320_u64.to_le_bytes());
        member[216..224].copy_from_slice(&336_u64.to_le_bytes());
        let row = member[192..256].to_vec();
        member.splice(256..256, row);
        let mut file = tempfile::tempfile()?;
        file.write_all(b"!<arch>\n")?;
        for _ in 0..2 {
            writeln!(file, "{:<48}{:<10}`", "unit.o/", member.len())?;
            file.write_all(&member)?;
            if member.len() % 2 == 1 {
                file.write_all(b"\n")?;
            }
        }
        let root = Region {
            file: &file,
            start: 0,
            len: file.metadata()?.len(),
        };
        let scanner = ArtifactScanner::physical(&[PathBuf::from("/private/fixture")]);
        assert!(archive_clean(root, &scanner, MAX_TABLES, 4 * charge)?);
        let err = archive_clean(root, &scanner, MAX_TABLES, 4 * charge - 1).unwrap_err();
        assert_eq!(err.to_string(), "ELF payload budget exhausted");
        Ok(())
    }

    #[test]
    fn archive_limits_cover_all_members_and_preserve_the_per_object_bound() -> CargoResult<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"!<arch>\n")?;
        let scanner = ArtifactScanner::physical(&[PathBuf::from("/private/fixture")]);
        let marker = b"/cargo/source";
        let member = object(marker, false);
        let tables = 192 + 16;
        let inflated = 65_533 + marker.len() as u64;
        for _ in 0..2 {
            writeln!(file, "{:<48}{:<10}\x60", "unit.o/", member.len())?;
            file.write_all(&member)?;
            if member.len() % 2 == 1 {
                file.write_all(b"\n")?;
            }
        }
        let root = Region {
            file: &file,
            start: 0,
            len: file.metadata()?.len(),
        };
        assert!(archive_clean(root, &scanner, tables * 2, inflated * 2)?);
        assert!(archive_clean(root, &scanner, tables * 2 - 1, inflated * 2).is_err());
        assert!(archive_clean(root, &scanner, tables * 2, inflated * 2 - 1).is_err());

        // Two individually admissible objects whose string tables exceed
        // 32 MiB in total. Sparse padding keeps the fixture small on disk.
        let mut file = tempfile::tempfile()?;
        file.write_all(b"!<arch>\n")?;
        let mut member = member;
        for size in [MAX_TABLES / 2, MAX_TABLES / 2, MAX_TABLES] {
            member[160..168].copy_from_slice(&size.to_le_bytes());
            writeln!(file, "{:<48}{:<10}\x60", "unit.o/", 256 + size)?;
            file.write_all(&member)?;
            file.seek(SeekFrom::Current((256 + size - member.len() as u64) as i64))?;
            let pos = file.stream_position()?;
            file.set_len(pos)?;
            assert_eq!(clean(&file, &scanner).unwrap_or(false), size < MAX_TABLES);
            file.seek(SeekFrom::End(0))?;
        }
        Ok(())
    }

    #[test]
    fn scan_physical_aliases_in_compressed_sections_and_archives() -> CargoResult<()> {
        let root = PathBuf::from("/private/fixture");
        let scanner = ArtifactScanner::physical(&[root]);
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("member");
        let check = |data: &[u8], accepted: bool| -> CargoResult<()> {
            fs::write(&path, data)?;
            assert_eq!(
                artifact_digest(&path, &scanner)?,
                accepted.then(|| ContentHash::of_bytes(data))
            );
            Ok(())
        };
        for gnu in [true, false] {
            for (name, allowed) in [("/private/fixture", false), ("/cargo/source", true)] {
                let mut elf = object(name.as_bytes(), gnu);
                assert!(!scanner.contains(&elf));
                check(&elf, allowed)?;
                let mut archive =
                    format!("!<arch>\n{:<48}{:<10}\x60\n", "unit.o/", elf.len()).into_bytes();
                archive.extend_from_slice(&elf);
                if elf.len() % 2 == 1 {
                    archive.push(b'\n');
                }
                check(&archive, allowed)?;
                elf.pop();
                check(&elf, false)?;
            }
        }
        let mut elf = object(b"/cargo/source", false);
        elf[272] = 2;
        check(&elf, false)?;
        elf[272] = 1;
        elf[280..288].copy_from_slice(&u64::MAX.to_le_bytes());
        check(&elf, false)?;
        elf[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        check(&elf, false)?;
        check(b"!<thin>\n", false)?;
        Ok(())
    }

    #[test]
    fn scan_physical_aliases_in_resources() {
        let path = PathBuf::from("/private/x \"z\"");
        let scanner = ArtifactScanner::physical(std::slice::from_ref(&path));
        for data in [
            path.to_str()
                .unwrap()
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
            path.to_str()
                .unwrap()
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect(),
            br#"/private/x \"z\""#.to_vec(),
            b"file:///private/x%20%22z%22".to_vec(),
        ] {
            assert!(scanner.contains(&data));
        }
        assert!(!scanner.contains(b"/cargo/source/x"));
    }
}
