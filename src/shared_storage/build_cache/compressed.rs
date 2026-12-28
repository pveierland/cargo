//! Inspect compressed ELF sections, including ELF members of ordinary ar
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
const MAX_INFLATED: u64 = 256 << 20;

struct Budget {
    tables: u64,
    inflated: u64,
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
        budget.inflated = budget
            .inflated
            .checked_sub(size)
            .context("oversized ELF payload")?;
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

    fn elf(self, budget: &mut Budget, scanner: &ArtifactScanner) -> CargoResult<bool> {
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

pub(super) fn clean(file: &File, scanner: &ArtifactScanner) -> CargoResult<bool> {
    let root = Region {
        file,
        start: 0,
        len: file.metadata()?.len(),
    };
    let mut budget = Budget {
        tables: MAX_TABLES,
        inflated: MAX_INFLATED,
    };
    let mut magic = [0; 8];
    if root.len >= 8 {
        root.read(0, &mut magic)?;
    }
    if &magic != b"!<arch>\n" {
        return if &magic == b"!<thin>\n" {
            Ok(false)
        } else {
            root.elf(&mut budget, scanner)
        };
    }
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
        if !member.elf(&mut budget, scanner)? {
            return Ok(false);
        }
        cursor += len + len % 2;
    }
    Ok(cursor == root.len)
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
