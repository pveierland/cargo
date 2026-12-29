//! Describe text independently of the worktree that produced it.
//!
//! The output and the environment of a build script contain the locations of
//! the worktree. Replace each of them with its role, and insert the locations
//! of another worktree when it uses the text.

use std::path::{Path, PathBuf};

use memchr::memmem::Finder;

use super::macros::Location;

/// What a directory is to a build script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Out,
    Package,
    Build,
    Workspace,
}

impl Role {
    const ALL: [Self; 4] = [Self::Out, Self::Package, Self::Build, Self::Workspace];

    /// Text from a program cannot contain this if it has no NUL characters.
    fn token(self) -> &'static str {
        match self {
            Self::Out => "\0out\0",
            Self::Package => "\0package\0",
            Self::Build => "\0build\0",
            Self::Workspace => "\0workspace\0",
        }
    }
}

#[derive(Clone)]
pub(super) struct Relocation {
    directories: Vec<(Role, PathBuf)>,
    /// Every way to write a directory, the most specific ones first.
    spellings: Vec<(Role, PathBuf)>,
}

impl Relocation {
    pub(super) fn new(directories: impl IntoIterator<Item = (Role, PathBuf)>) -> Self {
        let directories: Vec<_> = directories.into_iter().collect();
        let mut spellings = directories.clone();
        for (role, directory) in &directories {
            let real = Location::of(directory).path;
            if real != *directory {
                spellings.push((*role, real));
            }
        }
        spellings.sort_by_key(|(_, path)| std::cmp::Reverse(path.as_os_str().len()));
        Self {
            directories,
            spellings,
        }
    }

    /// Only accept the random digest inside a complete OUT_DIR spelling.
    /// A bare parent, an escaped name or traversal outside the output needs
    /// the original private directory, even in stdout and stderr.
    pub(super) fn references_parent(&self, marker: &Finder<'_>, bytes: &[u8]) -> bool {
        if marker.find(bytes).is_none() {
            return false;
        }
        // Placement withholds directories and symlinks with newlines in
        // their names. No walk inside a shared output can cross a line.
        bytes
            .split(|&b| matches!(b, 0 | b'\n'))
            .any(|line| self.line_references_parent(marker, line))
    }

    fn line_references_parent(&self, marker: &Finder<'_>, bytes: &[u8]) -> bool {
        let mut last_parent = None;
        marker.find_iter(bytes).any(|pos| {
            !self.spellings().any(|(role, path)| {
                if role != Role::Out {
                    return false;
                }
                let dir = path.as_os_str().as_encoded_bytes();
                let Some(rest) = marker
                    .find(dir)
                    .and_then(|offset| pos.checked_sub(offset))
                    .and_then(|start| bytes[start..].strip_prefix(dir))
                else {
                    return false;
                };
                if rest.first().is_some_and(|&next| is_name(next)) {
                    return false;
                }
                // Locate the final parent once per record, even in a long
                // generated command containing thousands of output paths.
                // Spaces can be part of a directory and Unicode punctuation
                // can mark the end of a path.
                let end = *last_parent.get_or_insert_with(|| {
                    bytes
                        .windows(3)
                        .enumerate()
                        .rev()
                        .find_map(|(i, part)| {
                            let end = i + 3;
                            (part == b"/.."
                                && bytes.get(end).is_none_or(|&b| !b.is_ascii() || !is_name(b)))
                            .then_some(end)
                        })
                        .unwrap_or(0)
                });
                let len = end.saturating_sub(bytes.len() - rest.len());
                if len == 0 {
                    return true;
                }
                // Require an unambiguous walk within Linux's pathname
                // limit. Don't repeatedly inspect overlapping paths.
                if len >= 4096 || marker.find(&rest[..len]).is_some() {
                    return false;
                }
                // A lexical depth check alone would allow link/.. to
                // escape when the link points back to the output itself.
                let mut current = path.to_owned();
                for part in rest[..len].split(|&b| b == b'/') {
                    match part {
                        b"" | b"." => continue,
                        b".." => {
                            if current == path || !current.pop() {
                                return false;
                            }
                        }
                        _ => {
                            let Ok(name) = std::str::from_utf8(part) else {
                                return false;
                            };
                            current.push(name);
                            if !current
                                .symlink_metadata()
                                .is_ok_and(|m| m.is_dir() || m.is_file())
                            {
                                return false;
                            }
                        }
                    }
                }
                true
            })
        })
    }

    /// Replace the locations in a text. Return `None` if the result would be
    /// ambiguous.
    pub(super) fn generalize(&self, text: &[u8]) -> Option<Vec<u8>> {
        if text.contains(&0) {
            return None;
        }
        let mut result = Vec::with_capacity(text.len());
        let mut position = 0;
        while let Some(rest) = text.get(position..).filter(|rest| !rest.is_empty()) {
            let found = self.spellings.iter().find(|(_, path)| {
                let path = path.as_os_str().as_encoded_bytes();
                rest.starts_with(path)
                    && rest.get(path.len()).is_none_or(|&next| !is_name(next))
                    && !continues_path(&text[..position])
            });
            if let Some((role, path)) = found {
                result.extend_from_slice(role.token().as_bytes());
                position += path.as_os_str().len();
            } else {
                result.push(rest[0]);
                position += 1;
            }
        }
        Some(result)
    }

    /// Insert the locations of this worktree. Return `None` if one of them is
    /// not known here.
    pub(super) fn specialize(&self, text: &str) -> Option<String> {
        let mut text = text.to_owned();
        for role in Role::ALL {
            if text.contains(role.token()) {
                let (_, directory) = self.directories.iter().find(|(r, _)| *r == role)?;
                text = text.replace(role.token(), directory.to_str()?);
            }
        }
        (!text.contains('\0')).then_some(text)
    }

    pub(super) fn spellings(&self) -> impl Iterator<Item = (Role, &Path)> {
        (self.spellings.iter()).map(|(role, path)| (*role, path.as_path()))
    }
}

fn is_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_') || !byte.is_ascii()
}

/// Whether the text ends inside of a path. An option such as `-L` can precede
/// a path without a separator.
fn continues_path(before: &[u8]) -> bool {
    (before.iter().rev())
        .take_while(|&&byte| is_name(byte) || byte == b'/')
        .any(|&byte| byte == b'/')
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn worktree(root: &str) -> Relocation {
        let root = Path::new(root);
        Relocation::new([
            (Role::Out, root.join("target/a/out")),
            (Role::Build, root.join("target")),
            (Role::Workspace, root.to_owned()),
        ])
    }

    #[test]
    fn text_moves_between_worktrees() {
        let first = worktree("/work");
        let second = worktree("/other/tree");
        let moved = |text: &str| {
            let text = first.generalize(text.as_bytes()).unwrap();
            second
                .specialize(std::str::from_utf8(&text).unwrap())
                .unwrap()
        };
        for (text, expected) in [
            ("/work", "/other/tree"),
            ("dir=/work/src\n", "dir=/other/tree/src\n"),
            ("-L/work/target/a/out/lib", "-L/other/tree/target/a/out/lib"),
            ("/work/target/a/outer", "/other/tree/target/a/outer"),
            ("/work:/work/b", "/other/tree:/other/tree/b"),
            // Other directories that only look similar.
            ("/work2/src /work-b", "/work2/src /work-b"),
            ("/usr/work/src", "/usr/work/src"),
        ] {
            assert_eq!(moved(text), expected);
        }
    }

    #[test]
    fn ambiguous_text() {
        assert!(worktree("/work").generalize(b"a\0out\0").is_none());
        let outside = Relocation::new([]);
        assert!(outside.specialize("\0package\0/a").is_none());
        assert!(outside.specialize("\0unknown\0/a").is_none());
        assert_eq!(outside.specialize("a").unwrap(), "a");
    }
}
