use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256 as Sha2_sha256};

use super::paths;

pub struct Sha256(Sha2_sha256);

impl Sha256 {
    pub fn new() -> Sha256 {
        let hasher = Sha2_sha256::new();
        Sha256(hasher)
    }

    pub fn update(&mut self, bytes: &[u8]) -> &mut Sha256 {
        let _ = self.0.update(bytes);
        self
    }

    pub fn update_file(&mut self, file: &File) -> io::Result<&mut Sha256> {
        self.update_file_with_buffer(file, &mut [0; 64 * 1024])
    }

    fn update_file_with_buffer(
        &mut self,
        mut file: &File,
        buf: &mut [u8],
    ) -> io::Result<&mut Sha256> {
        loop {
            let n = file.read(buf)?;
            if n == 0 {
                break Ok(self);
            }
            self.update(&buf[..n]);
        }
    }

    pub fn update_path<P: AsRef<Path>>(&mut self, path: P) -> Result<&mut Sha256> {
        self.update_path_with_buffer(path.as_ref(), &mut [0; 64 * 1024])
    }

    /// Like [`Self::update_path`], with a nonempty read buffer that can be
    /// reused when hashing many files.
    pub fn update_path_with_buffer(&mut self, path: &Path, buf: &mut [u8]) -> Result<&mut Sha256> {
        anyhow::ensure!(!buf.is_empty(), "empty checksum read buffer");
        let file = paths::open(path)?;
        self.update_file_with_buffer(&file, buf)
            .with_context(|| format!("failed to read `{}`", path.display()))?;
        Ok(self)
    }

    pub fn finish(&mut self) -> [u8; 32] {
        self.0.finalize_reset().into()
    }

    pub fn finish_hex(&mut self) -> String {
        hex::encode(self.finish())
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_buffer_hashes_only_bytes_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        let mut buffer = [0; 4];
        for bytes in [b"abcde".as_slice(), b"abcd", b"x", b""] {
            std::fs::write(&path, bytes)?;
            assert_eq!(
                Sha256::new()
                    .update_path_with_buffer(&path, &mut buffer)?
                    .finish(),
                Sha256::new().update(bytes).finish()
            );
        }
        std::fs::write(&path, b"nonempty")?;
        assert!(
            Sha256::new()
                .update_path_with_buffer(&path, &mut [])
                .is_err()
        );
        Ok(())
    }
}
