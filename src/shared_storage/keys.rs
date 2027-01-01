//! Validated content-addressed hash and key types for `storage/v2`.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

const LOOKUP_DOMAIN: &str = "cargo.lookup.v1";

/// Stack-allocated 64-character lowercase hex encoding of a 32-byte digest.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct HexDigest([u8; 64]);

impl HexDigest {
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: `HexDigest` is only constructed from ASCII lowercase hex digits.
        std::str::from_utf8(&self.0).expect("valid ASCII hex")
    }
}

impl Deref for HexDigest {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for HexDigest {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for HexDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated 32-byte BLAKE3 content digest, serialized as 64 lowercase hex
/// characters.
///
/// Wrapping the decoded bytes guarantees by construction that every
/// [`ContentHash`] has a valid 64-character hex representation, eliminating
/// ad-hoc length checks and preventing panics when partitioning paths by their
/// two-character hex prefix.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct ContentHash([u8; 32]);

/// Error returned when parsing a [`ContentHash`] or [`LookupKey`] from an
/// invalid hex string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InvalidContentHash;

impl fmt::Display for InvalidContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected 64 lowercase hexadecimal characters")
    }
}

impl std::error::Error for InvalidContentHash {}

impl ContentHash {
    /// Converts a [`blake3::Hash`] directly into a [`ContentHash`].
    pub(crate) fn from_blake3(hash: blake3::Hash) -> Self {
        Self(*hash.as_bytes())
    }

    /// Computes the BLAKE3 [`ContentHash`] of `bytes`.
    pub(crate) fn of_bytes(bytes: &[u8]) -> Self {
        Self::from_blake3(blake3::hash(bytes))
    }

    /// Parses a 64-character lowercase hexadecimal digest.
    pub(crate) fn from_hex(hex: &str) -> Result<Self, InvalidContentHash> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return Err(InvalidContentHash);
        }
        // All valid nibbles fit in four bits. Accumulate invalid digits
        // so parsing a valid digest does not branch on every digit.
        const NIBBLES: [u8; 256] = {
            let mut table = [u8::MAX; 256];
            let mut i = 0;
            while i < 16 {
                table[b"0123456789abcdef"[i] as usize] = i as u8;
                i += 1;
            }
            table
        };
        let mut out = [0u8; 32];
        let mut seen = 0;
        for (i, chunk) in bytes.chunks_exact(2).enumerate() {
            let hi = NIBBLES[chunk[0] as usize];
            let lo = NIBBLES[chunk[1] as usize];
            seen |= hi | lo;
            out[i] = (hi << 4) | lo;
        }
        if seen > 15 {
            return Err(InvalidContentHash);
        }
        Ok(Self(out))
    }

    /// Encodes the digest as a stack-allocated 64-character lowercase hex string.
    pub(crate) fn to_hex(self) -> HexDigest {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 64];
        for (i, &byte) in self.0.iter().enumerate() {
            out[i * 2] = HEX[(byte >> 4) as usize];
            out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
        }
        HexDigest(out)
    }

    /// Joins `<prefix>/<suffix>` onto `dir` where `<prefix>` is the first two
    /// hex characters and `<suffix>` is the remaining 62.
    pub(crate) fn partitioned_path(self, dir: &Path) -> PathBuf {
        let hex = self.to_hex();
        let s = hex.as_str();
        dir.join(&s[..2]).join(&s[2..])
    }

    /// Joins `<prefix>/<suffix><ext>` onto `dir`.
    pub(crate) fn partitioned_path_with_ext(self, dir: &Path, ext: &str) -> PathBuf {
        let hex = self.to_hex();
        let s = hex.as_str();
        dir.join(&s[..2]).join(format!("{}{ext}", &s[2..]))
    }
}

impl From<blake3::Hash> for ContentHash {
    fn from(hash: blake3::Hash) -> Self {
        Self::from_blake3(hash)
    }
}

impl From<ContentHash> for blake3::Hash {
    fn from(hash: ContentHash) -> Self {
        Self::from_bytes(hash.0)
    }
}

impl FromStr for ContentHash {
    type Err = InvalidContentHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.to_hex().as_str())
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({})", self.to_hex().as_str())
    }
}

impl Serialize for ContentHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.to_hex().as_str())
    }
}

impl<'de> Deserialize<'de> for ContentHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(de::Error::custom)
    }
}

/// Validated key naming a root in `storage/v2/index/`.
///
/// Distinct from [`ContentHash`] so lookup keys and object/manifest digests
/// cannot be swapped at call sites.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct LookupKey(ContentHash);

impl LookupKey {
    pub(crate) fn from_hash(hash: ContentHash) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(LOOKUP_DOMAIN);
        hasher.update(&hash.0);
        Self(hasher.finalize().into())
    }

    pub(crate) fn as_hash(self) -> ContentHash {
        self.0
    }
}

impl FromStr for LookupKey {
    type Err = InvalidContentHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ContentHash::from_hex(s).map(Self)
    }
}

impl fmt::Display for LookupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for LookupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LookupKey({})", self.0.to_hex().as_str())
    }
}

/// A portable path relative to one of a build's well-known roots, serialized
/// losslessly as raw path bytes.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) enum RootedPath {
    /// Relative to the build directory (`target/`).
    Build(Vec<u8>),
    /// Relative to the package root (directory containing `Cargo.toml`).
    Pkg(Vec<u8>),
    /// Relative to the workspace root.
    Ws(Vec<u8>),
    /// Relative to the `index`-th build script dependency's `OUT_DIR`.
    BuildScriptOut { index: usize, rel: Vec<u8> },
    /// Relative to the working directory of the compiler, as it reports the
    /// path. It can lead out of the directory.
    Cwd(Vec<u8>),
    /// The same location for every build.
    Absolute(Vec<u8>),
    /// The program that a search through `PATH` finds for this name.
    Program(Vec<u8>),
    /// The text of `PATH` itself.
    SearchPath,
}

/// Observed state of an input path recorded in a [`Candidate`](super::store::Candidate).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) enum InputDigest {
    /// The watched path did not exist on disk.
    Absent,
    /// Regular file matching the given BLAKE3 content hash.
    Blake3(ContentHash),
    /// Directory tree whose sorted relative paths and file hashes match the
    /// given BLAKE3 digest.
    DirTree(ContentHash),
    /// Whether the user can run the file.
    Execution(Execution),
    /// The path leads to this location, whose contents never change.
    Immutable(Vec<u8>),
    /// Only the type of the path is relevant.
    Kind(EntryKind),
    /// A symbolic link with this target.
    Link(Vec<u8>),
    /// A directory whose entries have the given names and types.
    Listing(ContentHash),
    /// No process-relative symlink or live Unix service at this path.
    MissingSocket,
    /// Additional evidence for a compiler observation, independent of the
    /// content digest of the same path reported in rustc dep-info.
    MacroPath {
        observation: ContentHash,
        input: MacroInput,
    },
}

/// Keep the pre-existing condition on a compiler path even if a macro
/// also observed its attributes. Only Contents belongs in dep-info.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) enum MacroInput {
    PathOnly,
    Contents(ContentHash),
    Immutable(Vec<u8>),
}

/// A search for a program skips a file that the user cannot run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) enum Execution {
    Permitted,
    Denied,
}

/// The type of an existing path after following symbolic links.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub(crate) enum EntryKind {
    File,
    Directory,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_hex_and_rejects_invalid_inputs() {
        let hash = ContentHash::of_bytes(b"hello world");
        let hex = hash.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(ContentHash::from_hex(&hex).unwrap(), hash);

        let json = serde_json::to_string(&hash).unwrap();
        assert_eq!(serde_json::from_str::<ContentHash>(&json).unwrap(), hash);

        let key = LookupKey::from_hash(hash);
        assert_ne!(key.to_string(), hex);
        assert_eq!(LookupKey::from_str(&key.to_string()).unwrap(), key);

        assert!(ContentHash::from_hex("").is_err());
        assert!(ContentHash::from_hex("abcd").is_err());
        assert!(ContentHash::from_hex(&hex.to_uppercase()).is_err());
        assert!(ContentHash::from_hex(&format!("{}z", &hex[..63])).is_err());
    }

    #[test]
    fn every_position_requires_a_lowercase_hex_digit() {
        let mut bytes = [b'0'; 64];
        for i in 0..64 {
            for digit in 0..=127 {
                bytes[i] = digit;
                let text = std::str::from_utf8(&bytes).unwrap();
                match ContentHash::from_hex(text) {
                    Ok(hash) => assert_eq!(hash.to_hex().as_str(), text),
                    Err(_) => assert!(!matches!(digit, b'0'..=b'9' | b'a'..=b'f')),
                }
            }
            bytes[i] = b'0';
        }
    }

    #[test]
    fn rooted_path_and_input_digest_round_trip() {
        let p = RootedPath::Pkg(b"src/lib.rs".to_vec());
        let json = serde_json::to_string(&p).unwrap();
        let back: RootedPath = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);

        let d = InputDigest::DirTree(ContentHash::of_bytes(b"tree"));
        assert_eq!(
            serde_json::from_str::<InputDigest>(&serde_json::to_string(&d).unwrap()).unwrap(),
            d
        );
        assert_eq!(
            serde_json::from_str::<InputDigest>(
                &serde_json::to_string(&InputDigest::Absent).unwrap()
            )
            .unwrap(),
            InputDigest::Absent
        );
    }
}
