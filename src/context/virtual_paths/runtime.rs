//! Advisory only. Debug information may contain many source locations, so
//! inspect the file-backed bytes of loadable segments. Never execute the
//! file, interpret its strings as paths, or use the result as a cache key.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use aho_corasick::AhoCorasick;
use anyhow::{Context as _, ensure};

use crate::{CargoResult, GlobalContext};

impl GlobalContext {
    /// Find virtual mount prefixes in the loadable image of an ELF artifact.
    pub fn virtual_runtime_paths(&self, path: &Path) -> CargoResult<String> {
        let layout = self
            .virtual_paths
            .as_ref()
            .context("missing virtual layout")?;
        let file = layout.open_executable(path)?;
        let prefixes = layout
            .entries
            .iter()
            .flat_map(|mount| [Some(mount.logical.clone()), layout.sibling(mount)])
            .flatten()
            .collect::<BTreeSet<_>>();
        let prefixes: Vec<_> = prefixes.into_iter().collect();
        let hosts = layout
            .host_locations()
            .iter()
            .map(PathBuf::as_path)
            .chain(layout.mounts().map(|(_, host)| host))
            .collect::<BTreeSet<_>>();
        let found = inspect(&file, &prefixes, &hosts)?;
        let found = found
            .iter()
            .map(|path| path.to_str().context("non-UTF-8 virtual mount name"))
            .collect::<CargoResult<Vec<_>>>()?;
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "scope": "elf-loadable-bytes",
            "matched_prefixes": found,
            "guidance": "A prefix can be an unused literal. A missing match cannot establish relocatability. Use the same virtual layout to resolve embedded paths, or rebuild with virtual-paths.runtime = 'host' for physical paths."
        }))?)
    }
}

/// Bound both header parsing and aggregate I/O, including repeated segments.
/// ELF32/64 program header offsets and sizes follow the System V ABI.
fn inspect<'a>(
    file: &File,
    prefixes: &'a [PathBuf],
    hosts: &BTreeSet<&Path>,
) -> CargoResult<BTreeSet<&'a Path>> {
    let before = file.metadata()?;
    let mut header = [0; 64];
    file.read_exact_at(&mut header, 0)?;
    ensure!(
        &header[..4] == b"\x7fELF" && matches!(header[5], 1 | 2) && header[6] == 1,
        "invalid ELF identification"
    );
    let word = |bytes: &[u8]| {
        if header[5] == 1 {
            bytes
                .iter()
                .rev()
                .fold(0u64, |n, b| (n << 8) | u64::from(*b))
        } else {
            bytes.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b))
        }
    };
    ensure!(
        matches!(word(&header[16..18]), 2 | 3),
        "expected an ELF executable or position-independent image"
    );
    let (offset, stride, count, size) = match header[4] {
        1 => (
            word(&header[28..32]),
            word(&header[42..44]),
            word(&header[44..46]),
            32,
        ),
        2 => (
            word(&header[32..40]),
            word(&header[54..56]),
            word(&header[56..58]),
            56,
        ),
        _ => anyhow::bail!("invalid ELF class"),
    };
    ensure!(
        stride == size
            && (1..=1024).contains(&count)
            && offset <= before.len()
            && stride * count <= before.len() - offset,
        "invalid ELF program header table"
    );
    let matcher = AhoCorasick::new(prefixes.iter().map(|p| p.as_os_str().as_encoded_bytes()))?;
    // A physical path can end with a logical mount name, for example
    // /usr/local/cargo/registry. Check known aliases at the same end
    // offset, even when their leading bytes fall in the preceding chunk.
    let overlap = hosts
        .iter()
        .map(|host| host.as_os_str().len())
        .fold(matcher.max_pattern_len(), usize::max)
        .saturating_sub(1);
    ensure!(overlap < 65536, "oversized virtual mount name");
    let mut buffer = vec![0; 65536 + overlap];
    let mut found = BTreeSet::new();
    let mut budget = 1024_u64 * 1024 * 1024;
    let mut executable = false;
    for index in 0..count {
        let mut entry = [0; 56];
        file.read_exact_at(&mut entry[..stride as usize], offset + index * stride)?;
        if word(&entry[..4]) != 1 {
            continue;
        }
        let (start, len, flags) = if stride == 32 {
            (
                word(&entry[4..8]),
                word(&entry[16..20]),
                word(&entry[24..28]),
            )
        } else {
            (
                word(&entry[8..16]),
                word(&entry[32..40]),
                word(&entry[4..8]),
            )
        };
        ensure!(
            start <= before.len() && len <= before.len() - start,
            "invalid ELF loadable range"
        );
        budget = budget.checked_sub(len).context("oversized ELF image")?;
        executable |= flags & 1 != 0 && len > 0;
        // Keep enough preceding bytes for matches crossing the buffer
        // boundary. Overlapping names such as /cargo/a and /cargo/assets
        // must not hide each other.
        let mut pos = 0;
        let mut carry = 0;
        while pos < len {
            let n = (len - pos).min(65536) as usize;
            file.read_exact_at(&mut buffer[carry..carry + n], start + pos)?;
            let used = carry + n;
            for hit in matcher.find_overlapping_iter(&buffer[..used]) {
                if hit.end() <= carry
                    || hosts.iter().any(|host| {
                        let bytes = host.as_os_str().as_encoded_bytes();
                        bytes.len() > hit.len() && buffer[..hit.end()].ends_with(bytes)
                    })
                {
                    continue;
                }
                found.insert(prefixes[hit.pattern().as_usize()].as_path());
            }
            carry = overlap.min(used);
            buffer.copy_within(used - carry..used, 0);
            pos += n as u64;
        }
    }
    ensure!(executable, "missing executable ELF segment");
    let after = file.metadata()?;
    ensure!(
        before.len() == after.len()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "artifact changed during inspection"
    );
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elf32_and_big_endian_load_ranges_discount_known_host_suffixes() {
        let file = tempfile::tempfile().unwrap();
        for wide in [false, true] {
            for big in [false, true] {
                let mut elf = vec![0u8; 66000];
                elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
                elf[4] += u8::from(wide);
                elf[5] += u8::from(big);
                let mut set = |at: usize, width: usize, value: u64| {
                    if big {
                        elf[at..at + width].copy_from_slice(&value.to_be_bytes()[8 - width..]);
                    } else {
                        elf[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
                    }
                };
                set(16, 2, 2);
                if wide {
                    set(32, 8, 64);
                    set(54, 2, 56);
                    set(56, 2, 1);
                    set(64, 4, 1);
                    set(68, 4, 5);
                    set(72, 8, 128);
                    set(96, 8, 65800);
                } else {
                    set(28, 4, 52);
                    set(42, 2, 32);
                    set(44, 2, 1);
                    set(52, 4, 1);
                    set(56, 4, 128);
                    set(68, 4, 65800);
                    set(76, 4, 5);
                }
                let host = "/usr/local/cargo/registry";
                let start = 65536 + 128 - 12;
                elf[start..start + host.len()].copy_from_slice(host.as_bytes());
                elf[300..315].copy_from_slice(b"xx/cargo/source");
                file.write_all_at(&elf, 0).unwrap();
                let names = ["/cargo/registry", "/cargo/source"].map(PathBuf::from);
                let hosts = BTreeSet::from([Path::new(host)]);
                let found = inspect(&file, &names, &hosts).unwrap();
                assert_eq!(found, BTreeSet::from([names[1].as_path()]));
            }
        }
    }

    #[test]
    fn load_ranges_exclude_debug_bytes_and_preserve_overlapping_prefixes() {
        let file = tempfile::tempfile().unwrap();
        let mut elf = vec![0u8; 66000];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16] = 3;
        elf[32] = 64;
        elf[54] = 56;
        elf[56] = 1;
        elf[64] = 1;
        elf[68] = 5;
        elf[96..104].copy_from_slice(&65800u64.to_le_bytes());
        elf[65532..65545].copy_from_slice(b"/cargo/assets");
        elf[65900..65912].copy_from_slice(b"/cargo/debug");
        file.write_all_at(&elf, 0).unwrap();
        let names = ["/cargo/a", "/cargo/assets", "/cargo/debug"].map(PathBuf::from);
        let found = inspect(&file, &names, &BTreeSet::new()).unwrap();
        assert_eq!(
            found,
            BTreeSet::from([names[0].as_path(), names[1].as_path()])
        );
        file.write_all_at(&u64::MAX.to_le_bytes(), 96).unwrap();
        assert!(inspect(&file, &names, &BTreeSet::new()).is_err());
        file.write_all_at(&u64::MAX.to_le_bytes(), 32).unwrap();
        assert!(inspect(&file, &names, &BTreeSet::new()).is_err());
    }
}
