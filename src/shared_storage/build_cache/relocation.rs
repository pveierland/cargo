//! Resolve script inputs and outputs across worktrees.
//!
//! The output and the environment of a build script contain the locations of
//! the worktree. Replace each of them with its role, and insert the locations
//! of another worktree when it uses the text. When a script can reach an
//! input through several roots, check that each lookup remains valid.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};

use super::macros::Location;
use super::{ContentHash, KeyHasher};

const SCRIPT_PARENT_DOMAIN: &str = "script-parent-v1";

/// What a directory is to a build script.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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
    /// A linked registry or Git package anchors parent lookups even
    /// though its location in script output must not be rewritten.
    linked_package: Option<[PathBuf; 2]>,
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
            linked_package: None,
        }
    }

    pub(super) fn observe_package_link(&mut self, logical: &Path, real: &Path) {
        debug_assert!(self.roots(Role::Package).is_none());
        self.linked_package = Some([logical.to_owned(), real.to_owned()]);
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

    /// Keep the logical and resolved names distinct even when they happen
    /// to coincide here. They may differ in another worktree.
    pub(super) fn roots(&self, role: Role) -> Option<[&Path; 2]> {
        if role == Role::Package
            && let Some([logical, real]) = &self.linked_package
        {
            return Some([logical, real]);
        }
        let (_, logical) = self.directories.iter().find(|(kind, _)| *kind == role)?;
        let real = self
            .spellings()
            .find(|&(kind, path)| kind == role && path != logical)
            .map(|(_, path)| path)
            .unwrap_or(logical);
        Some([logical, real])
    }

    pub(super) fn spellings(&self) -> impl Iterator<Item = (Role, &Path)> {
        (self.spellings.iter()).map(|(role, path)| (*role, path.as_path()))
    }
}

/// A script can discard components before opening a file. Its absolute
/// name alone no longer identifies which directory it started from.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Parents(BTreeMap<Role, Bindings>);

#[derive(Default, Serialize, Deserialize)]
struct Bindings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    position: Option<ContentHash>,
    /// One per spelling in Relocation::roots, logical then resolved.
    external: [Option<Ancestor>; 2],
    below: [Option<Prefix>; 2],
}

/// A name below a movable root has two checked aliases. It can be looked
/// up directly under the new root, or via the old workspace-relative or
/// absolute name. If a script climbed before appending a literal suffix,
/// the lookup uses a prefix of the new path and a suffix of the old one.
/// When only one component changes, every such splice is one of the
/// checked aliases. This includes separate `/scratch/<checkout>/target`
/// directories and the dynamic loader's negative probes below them.
#[derive(Serialize, Deserialize)]
struct Prefix {
    absolute: bool,
    components: Vec<ContentHash>,
}

impl Prefix {
    fn of(root: &Path, workspace: &Path) -> Self {
        let path = root.strip_prefix(workspace).unwrap_or(root);
        Self {
            absolute: path.is_absolute(),
            components: path
                .components()
                .map(|c| ContentHash::of_bytes(c.as_os_str().as_encoded_bytes()))
                .collect(),
        }
    }

    fn matches(&self, root: &Path, workspace: &Path) -> bool {
        let other = Self::of(root, workspace);
        self.absolute == other.absolute
            && self.components.len() == other.components.len()
            && self
                .components
                .iter()
                .zip(&other.components)
                .filter(|(a, b)| a != b)
                .count()
                <= 1
    }
}

#[derive(Serialize, Deserialize)]
struct Ancestor {
    depth: usize,
    digest: ContentHash,
}

impl Ancestor {
    fn matches(&self, root: &Path) -> bool {
        root.ancestors().nth(self.depth).is_some_and(|path| {
            ContentHash::of_bytes(path.as_os_str().as_encoded_bytes()) == self.digest
        })
    }
}

impl Parents {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Return whether some root can reach this input through an ancestor
    /// outside the workspace. That lookup needs the original absolute name
    /// as well as any alias under a different, independently movable root.
    pub(super) fn observe(&mut self, path: &Path, relocation: &Relocation) -> bool {
        let workspace = relocation.roots(Role::Workspace).unwrap();
        let mut absolute = false;
        for role in [Role::Workspace, Role::Build, Role::Package] {
            let Some(roots) = relocation.roots(role) else {
                continue;
            };
            // An editable package at the workspace root is already bound
            // there. A build root at the workspace can still move away.
            if role != Role::Build
                && roots == workspace
                && roots.iter().any(|dir| path.starts_with(dir))
            {
                continue;
            }
            let bindings = self.0.entry(role).or_default();
            for (index, dir) in roots.into_iter().enumerate() {
                // A read below the resolved root can be a sibling of the
                // link. Check the two paths independently.
                if path.starts_with(dir) {
                    bindings.below[index].get_or_insert_with(|| Prefix::of(dir, workspace[index]));
                    continue;
                }
                // The workspace alias follows the input, provided a script
                // starting at this root still climbs from the same position.
                if dir.starts_with(workspace[index]) && path.starts_with(workspace[index]) {
                    bindings
                        .position
                        .get_or_insert_with(|| position(roots, workspace));
                    continue;
                }
                absolute = true;
                // Even reaching / takes a specific number of parent steps.
                // A deeper checkout could stop at a different directory.
                let common = dir
                    .components()
                    .zip(path.components())
                    .take_while(|(left, right)| left == right)
                    .count();
                let depth = dir.components().count() - common;
                let slot = &mut bindings.external[index];
                // Matching the closest ancestor at its observed depth also
                // proves all ancestors above it.
                if slot.as_ref().is_none_or(|old| depth < old.depth) {
                    let ancestor = dir.ancestors().nth(depth).unwrap();
                    *slot = Some(Ancestor {
                        depth,
                        digest: ContentHash::of_bytes(ancestor.as_os_str().as_encoded_bytes()),
                    });
                }
            }
        }
        absolute
    }

    pub(super) fn matches(&self, relocation: &Relocation) -> bool {
        let Some(workspace) = relocation.roots(Role::Workspace) else {
            return self.is_empty();
        };
        self.0.iter().all(|(&role, bindings)| {
            let Some(roots) = relocation.roots(role) else {
                return false;
            };
            if let Some(expected) = bindings.position
                && position(roots, workspace) != expected
            {
                return false;
            }
            roots.into_iter().enumerate().all(|(i, root)| {
                bindings.external[i]
                    .as_ref()
                    .is_none_or(|proof| proof.matches(root))
                    && bindings.below[i]
                        .as_ref()
                        .is_none_or(|proof| proof.matches(root, workspace[i]))
            })
        })
    }
}

fn position(roots: [&Path; 2], workspace: [&Path; 2]) -> ContentHash {
    let mut hash = KeyHasher::new(SCRIPT_PARENT_DOMAIN);
    for ((dir, base), field) in roots.into_iter().zip(workspace).zip(["logical", "real"]) {
        if let Some(parent) = dir.parent()
            && let Ok(name) = parent.strip_prefix(base)
        {
            hash.field(field, name.as_os_str().as_encoded_bytes());
        }
    }
    hash.finish_hash()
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
    use crate::CargoResult;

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

    #[test]
    fn a_parent_walk_must_reach_one_of_the_checked_aliases() {
        let root = Path::new("/work");
        let prefix = Prefix::of(Path::new("/work/a/target"), root);
        let next = Path::new("/next");
        for (build, matches) in [
            ("/next/a/target", true),
            ("/next/a/other", true),
            ("/next/b/target", true),
            ("/next/b/other", false),
            ("/next/target", false),
            ("/next/dir/a/target", false),
            ("/target", false),
        ] {
            assert_eq!(prefix.matches(Path::new(build), next), matches, "{build}");
        }
    }

    #[test]
    fn a_resolved_input_can_be_a_sibling_of_the_link() -> CargoResult<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let workspace = root.path().canonicalize()?;
        for dir in ["a/target", "a/other", "b/target"] {
            std::fs::create_dir_all(workspace.join(dir))?;
        }
        symlink("target", workspace.join("a/link"))?;
        symlink("../a/other", workspace.join("b/link"))?;
        let tree = |link: &str| {
            Relocation::new([
                (Role::Workspace, workspace.clone()),
                (Role::Build, workspace.join(link)),
            ])
        };
        let mut parents = Parents::default();
        parents.observe(&workspace.join("a/target/input"), &tree("a/link"));
        assert!(parents.matches(&tree("a/link")));
        assert!(!parents.matches(&tree("b/link")));
        Ok(())
    }

    #[test]
    fn observed_ancestor_keeps_its_depth() {
        let tree = |root: &str| {
            let root = Path::new(root);
            Relocation::new([
                (Role::Workspace, root.to_owned()),
                (Role::Package, root.to_owned()),
                (Role::Build, root.join("target")),
            ])
        };
        let first = tree("/checkout/user/main");
        let nested = tree("/checkout/user/main/.worktrees/next");
        let mut parents = Parents::default();
        parents.observe(Path::new("/checkout/user/main/input"), &first);
        assert!(parents.matches(&nested));

        let mut top = Parents::default();
        top.observe(Path::new("/config"), &tree("/app"));
        assert!(top.matches(&tree("/other")));
        assert!(!top.matches(&tree("/srv/app")));

        // A name alone cannot distinguish a tool's absolute input from a
        // workspace-relative search for the same file.
        parents.observe(Path::new("/usr/bin/tool"), &first);
        assert!(!parents.matches(&nested));
        parents.observe(Path::new("/checkout/user/.gitconfig"), &first);
        parents.observe(Path::new("/checkout/other"), &first);
        assert!(parents.matches(&tree("/checkout/user/sibling")));
        assert!(!parents.matches(&nested));
        assert!(!parents.matches(&tree("/checkout/elsewhere/main")));
    }

    #[test]
    fn build_parents_follow_the_real_workspace() -> CargoResult<()> {
        let root = tempfile::tempdir()?;
        let identity = |name: &str, external: bool| -> CargoResult<ContentHash> {
            let disk = root.path().join(format!("{name}-disk"));
            let workspace = root.path().join(name);
            std::fs::create_dir(&disk)?;
            std::os::unix::fs::symlink(&disk, &workspace)?;
            let build = workspace.join("target");
            if external {
                std::os::unix::fs::symlink(root.path(), &build)?;
            } else {
                std::fs::create_dir(&build)?;
            }
            let relocation = Relocation::new([
                (Role::Workspace, workspace.clone()),
                (Role::Build, build.clone()),
            ]);
            Ok(position(
                relocation.roots(Role::Build).unwrap(),
                relocation.roots(Role::Workspace).unwrap(),
            ))
        };
        let first = identity("first", false)?;
        assert_eq!(first, identity("other", false)?);
        assert_ne!(first, identity("external", true)?);
        Ok(())
    }
}
